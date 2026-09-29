//! Server-oriented data from a pinned osrsreboxed-db checkout
//! (<https://github.com/RSPSApp/osrsreboxed-db>): shops with the shopkeeper
//! NPC ids and menu option that open them, drop tables keyed by NPC id with
//! their roll weights and shared subtables, slayer-master task lists, NPC menu
//! options from the cache definitions, and runnable dialogue compiled from the
//! Wiki's transcripts with an NPC-id index of candidate pages and variants.
//! `reboxed-index` validates those JSON exports and stores one document per
//! key in the Wiki database; the tools read documents back by id or name.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    marker::PhantomData,
    path::Path,
};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::code::{git, validate_checkout};
use crate::index::{Provenance, SourceRef};

pub(crate) const ORIGIN: &str = "https://github.com/RSPSApp/osrsreboxed-db";
const SHOPS_BY_NPC: &str = "docs/shops-by-npc.json";
const SHOPS: &str = "docs/shops-items-by-shop.json";
const DROPS: &str = "docs/drops-json/npc-drops.json";
const SUBTABLES: &str = "docs/drops-json/subtables.json";
const SLAYER: &str = "docs/slayer-tasks.json";
const ITEMS: &str = "docs/items-summary.json";
const INTERACTIONS: &str = "docs/npcs-interactions.json";
const DIALOGUE_INDEX: &str = "docs/npc-dialogue-index.json";
/// The same records as `npc-dialogues.json` and each `dialogues/<hash>.json` shard.
const DIALOGUES: &str = "docs/npc-dialogues-minified.json";
const DIALOGUE_LICENSE: &str = "docs/npcs-dialogues.LICENSE";
const FILES: [&str; 10] = [
    SHOPS_BY_NPC,
    SHOPS,
    DROPS,
    SUBTABLES,
    SLAYER,
    ITEMS,
    INTERACTIONS,
    DIALOGUE_INDEX,
    DIALOGUES,
    DIALOGUE_LICENSE,
];
/// The variant a record kept as one conversation (`steps`) stands for.
const FLAT_VARIANT: &str = "standard-dialogue";
const DIALOGUE_ATTRIBUTION: &str = "osrsreboxed-db contributors, from dialogue transcribed by Old School RuneScape Wiki contributors (additional terms: https://meta.weirdgloop.org/w/Licensing); game dialogue copyright Jagex (docs/npcs-dialogues.LICENSE)";
/// Names listed when a lookup matches nothing.
const SUGGESTIONS: usize = 10;

/// A count, or the Wiki's word for one (such as `infinite` or `N/A`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Amount {
    Count(i64),
    Text(String),
}

/// How one NPC opens one shop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopOpener {
    #[serde(alias = "shop_name")]
    pub shop_name: String,
    /// The menu option, such as `Trade`; null when the NPC has none for it.
    pub option: Option<String>,
    /// Its 1-based cache menu slot (`op1`..`op5`).
    #[serde(alias = "option_slot")]
    pub option_slot: Option<u8>,
    /// `click` (use the slot), `dialogue` (the shop opens from conversation), or
    /// `unknown` (no menu options are known for this NPC id). Null never means slot 1.
    #[serde(alias = "option_source")]
    pub option_source: String,
}

/// The shops one NPC opens.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcShops {
    #[serde(default, alias = "npc_id")]
    pub npc_id: u32,
    pub name: String,
    pub shops: Vec<ShopOpener>,
}

/// A shop's pricing, in per-mille of an item's value (1000 = 100%).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopPricing {
    #[serde(alias = "sells_at")]
    pub sells_at: Option<u32>,
    #[serde(alias = "buys_at")]
    pub buys_at: Option<u32>,
    /// Price change per item of stock difference.
    #[serde(alias = "change_per")]
    pub change_per: Option<u32>,
    pub currency: String,
}

/// An NPC that runs a shop.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopOwner {
    pub name: String,
    #[serde(alias = "wiki_page")]
    pub wiki_page: String,
    #[serde(alias = "npc_ids")]
    pub npc_ids: Vec<u32>,
    pub option: Option<String>,
    #[serde(alias = "option_slot")]
    pub option_slot: Option<u8>,
    #[serde(alias = "option_source")]
    pub option_source: String,
}

/// One stocked item.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopItem {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    pub stock: Option<Amount>,
    /// Restock time in game ticks per item.
    #[serde(alias = "restock_time")]
    pub restock_time: Option<Amount>,
    /// Only when it differs from the shop's currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

/// A shop, its owners, and its stock.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Shop {
    /// The shop's Wiki name.
    #[serde(default)]
    pub shop: String,
    #[serde(alias = "shop_info")]
    pub pricing: ShopPricing,
    pub owners: Vec<ShopOwner>,
    pub items: Vec<ShopItem>,
}

/// One roll outcome of a drop table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DropEntry {
    /// The Wiki drop-table section, such as `100%`, `Weapons and armour`, or `Pre-roll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(default, alias = "item_id", skip_serializing_if = "Option::is_none")]
    pub item_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Minimum and maximum quantity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<[u32; 2]>,
    /// The Wiki's quantity text, when it is not a plain range.
    #[serde(
        default,
        alias = "quantity_raw",
        skip_serializing_if = "Option::is_none"
    )]
    pub quantity_raw: Option<String>,
    /// Chance numerator on its roll: `weight` in `outOf`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    #[serde(default, alias = "out_of", skip_serializing_if = "Option::is_none")]
    pub out_of: Option<u32>,
    /// Chance as a fraction of one kill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rarity: Option<f64>,
    #[serde(default, alias = "rarity_raw", skip_serializing_if = "Option::is_none")]
    pub rarity_raw: Option<String>,
    /// A shared table this outcome rolls instead of an item (see `sharedTables`).
    #[serde(
        default,
        alias = "shared_table",
        skip_serializing_if = "Option::is_none"
    )]
    pub shared_table: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always: bool,
    /// The outcome rolls independently of the main table.
    #[serde(
        default,
        alias = "separate_roll",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub separate_roll: bool,
    /// Rolled before the main table.
    #[serde(
        default,
        alias = "pre_roll",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub pre_roll: bool,
    /// The empty outcome of the roll.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nothing: bool,
    /// The rarity was inferred rather than stated by the Wiki.
    #[serde(
        default,
        alias = "assumed_rarity",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub assumed_rarity: bool,
    /// Drops as a scroll box once X Marks the Spot is complete.
    #[serde(
        default,
        alias = "clue_scroll_box",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub clue_scroll_box: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One drop table (a Wiki drop-table heading of one monster page).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DropTable {
    #[serde(alias = "table_id")]
    pub table_id: String,
    pub label: String,
    #[serde(alias = "table_name")]
    pub table_name: String,
    #[serde(alias = "wiki_page")]
    pub wiki_page: String,
    /// The main table's roll size, when the Wiki gives one.
    #[serde(
        default,
        alias = "main_max_roll",
        skip_serializing_if = "Option::is_none"
    )]
    pub main_max_roll: Option<u32>,
    /// Kills on a Konar task roll a brimstone key.
    #[serde(
        default,
        alias = "brimstone_key_roll",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub brimstone_key_roll: bool,
    #[serde(
        default,
        alias = "brimstone_konar_bonus",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub brimstone_konar_bonus: bool,
    pub entries: Vec<DropEntry>,
    /// Tertiary rolls, made alongside the main table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tertiary: Vec<DropEntry>,
    /// Drop names that matched no item id.
    #[serde(
        default,
        alias = "unresolved_items",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub unresolved_items: Vec<String>,
}

/// A table many monsters roll, such as the rare drop table or the gem table.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SharedTable {
    pub name: String,
    #[serde(alias = "wiki_label")]
    pub wiki_label: String,
    #[serde(alias = "wiki_page")]
    pub wiki_page: String,
    pub entries: Vec<DropEntry>,
}

/// The drop tables one NPC id rolls.
#[derive(Debug, Clone, Deserialize)]
struct NpcDrops {
    npc_id: u32,
    name: String,
    wiki_page: String,
    tables: Vec<String>,
}

#[derive(Deserialize)]
struct DropsExport {
    meta: DropsMeta,
    tables: BTreeMap<String, DropTable>,
    npcs: BTreeMap<String, NpcDrops>,
}

#[derive(Deserialize)]
struct DropsMeta {
    generated: String,
}

/// One task a slayer master assigns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SlayerTask {
    pub slug: String,
    pub name: String,
    /// Minimum and maximum kills assigned.
    pub quantity: [u32; 2],
    /// The range once the task is extended.
    #[serde(alias = "extended_quantity")]
    pub extended_quantity: Option<[u32; 2]>,
    #[serde(alias = "slayer_level")]
    pub slayer_level: u32,
    #[serde(alias = "combat_level")]
    pub combat_level: u32,
    pub weight: u32,
    /// Lowercase NPC names that count towards the task.
    #[serde(alias = "npc_names")]
    pub npc_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<String>,
}

/// A slayer master's assignment list; masters sharing one list share an entry.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SlayerMaster {
    #[serde(default, alias = "npc_ids")]
    pub npc_ids: Vec<u32>,
    pub name: String,
    /// The master's `Transcript:` page title, for get_wiki_dialogue.
    pub dialogue: String,
    /// All of the master's tasks; with `task` only the matching ones.
    pub tasks: Vec<SlayerTask>,
    /// The sum of every task weight, the denominator of a task's chance.
    #[serde(default)]
    pub total_weight: u32,
}

#[derive(Deserialize)]
struct ItemSummary {
    name: String,
}

/// `get_shop_stock` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopStockOutput {
    /// With `npc`: each matching NPC id and how it opens its shops.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub npcs: Vec<NpcShops>,
    pub shops: Vec<Shop>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// NPC ids sharing a name and the same drop tables.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcDropGroup {
    pub npc_ids: Vec<u32>,
    pub name: String,
    pub wiki_page: String,
    /// `tableId`s from `tables`, each rolled on every kill.
    pub tables: Vec<String>,
}

/// `get_npc_drops` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcDropsOutput {
    pub npcs: Vec<NpcDropGroup>,
    pub tables: Vec<DropTable>,
    /// Every shared table an entry references, with its own entries.
    pub shared_tables: Vec<SharedTable>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// `get_slayer_tasks` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SlayerTasksOutput {
    pub masters: Vec<SlayerMaster>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// One menu option of an NPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NpcOption {
    /// The 1-based cache menu slot (`op1`..`op5`).
    pub slot: u8,
    /// Its label, such as `Talk-to` or `Trade`.
    pub option: String,
}

/// A transcript page and the variants the dialogue index lists in it for an NPC id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DialogueCandidate {
    /// `Transcript:<title>`, for get_npc_dialogue.
    pub page: String,
    /// Conversations (variant names) in that page.
    pub variants: Vec<String>,
}

/// One NPC id of a group.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcRef {
    pub id: u32,
    /// The cache (gameval) name, which tells same-named variants apart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_name: Option<String>,
}

/// NPC ids sharing a name, menu options, dialogue candidates, shops, and data flags.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcInteractions {
    pub ids: Vec<NpcRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Menu options by slot; the lowest slot is the left-click action. Empty when the
    /// cache gives the NPC none.
    pub options: Vec<NpcOption>,
    /// Transcript pages and variants the dialogue index lists for these ids: candidates
    /// to choose between by quest state, not a routing decision.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dialogues: Vec<DialogueCandidate>,
    /// The shops these ids open and how (stock: get_shop_stock).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shops: Vec<ShopOpener>,
    /// get_npc_drops has drop tables for these ids.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub drops: bool,
    /// get_slayer_tasks has these ids' assignment list.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub slayer_master: bool,
}

/// `get_npc_interactions` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcInteractionsOutput {
    pub npcs: Vec<NpcInteractions>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// `get_npc_dialogue` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NpcDialogueOutput {
    /// `Transcript:<title>`.
    pub page: String,
    /// The page's conversations in page order; a page kept as one conversation has
    /// only `standard-dialogue`.
    pub variants: Vec<String>,
    /// The export's default conversation: a heading heuristic, never a quest-state
    /// check. Null when every conversation is post-quest or conditional.
    pub default: Option<String>,
    /// The conversation whose steps follow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// NPC ids whose dialogue-index entry lists this page and variant.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub npc_ids: Vec<u32>,
    /// The conversation in osrsreboxed-db's runnable step format.
    pub steps: Vec<Value>,
    /// Shared branches the steps `call` (play the branch, then resume the caller), by id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub branches: BTreeMap<String, Vec<Value>>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// `npcs-interactions.json`: menu options from the cache's NPC definitions.
#[derive(Deserialize)]
struct InteractionsExport {
    npcs: BTreeMap<String, InteractionRow>,
}

#[derive(Deserialize)]
struct InteractionRow {
    npc_id: u32,
    name: Option<String>,
    cache_name: Option<String>,
    /// Label by 1-based slot, `"1"`..`"5"`.
    options: BTreeMap<String, String>,
}

/// The stored `npc_interactions` document of one NPC id.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredInteractions {
    cache_name: Option<String>,
    options: Vec<NpcOption>,
}

/// One page of `npc-dialogues-minified.json`: either one conversation (`steps`), or a
/// `default` and `variants`; both can have shared `branches`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DialogueRecord {
    steps: Option<Vec<Value>>,
    #[serde(default)]
    default: Option<String>,
    variants: Option<Ordered<Vec<Value>>>,
    #[serde(default)]
    branches: BTreeMap<String, Vec<Value>>,
}

/// The stored `dialogue` document of one transcript page.
#[derive(Debug, Serialize, Deserialize)]
struct StoredDialogue {
    default: Option<String>,
    /// `(name, steps)` in page order.
    variants: Vec<(String, Vec<Value>)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    branches: BTreeMap<String, Vec<Value>>,
    /// `(npc id, variants)` of each dialogue-index entry naming the page, by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    npcs: Vec<(u32, Vec<String>)>,
}

/// A JSON object's entries in document order (serde_json's `Map` sorts its keys).
struct Ordered<V>(Vec<(String, V)>);

impl<'de, V: Deserialize<'de>> Deserialize<'de> for Ordered<V> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Entries<V>(PhantomData<V>);

        impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for Entries<V> {
            type Value = Ordered<V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Ordered(entries))
            }
        }

        deserializer.deserialize_map(Entries(PhantomData))
    }
}

/// What `rebuild` stored.
pub struct ReboxedCounts {
    pub shops: usize,
    pub npc_drops: usize,
    pub slayer_masters: usize,
    pub npc_interactions: usize,
    pub dialogue_npcs: usize,
    pub dialogues: usize,
}

/// Recorded in `meta` under `reboxed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReboxedMeta {
    commit: String,
    committed_at: String,
    indexed_at: String,
    /// When the drop export was generated from the Wiki.
    drops_generated: String,
    /// Git blob id of each export, by path.
    blobs: BTreeMap<String, String>,
}

/// Adds the osrsreboxed-db document table to an existing Wiki index.
pub(crate) fn create_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS reboxed_documents(
           kind TEXT NOT NULL,
           key TEXT NOT NULL,
           name TEXT NOT NULL,
           json TEXT NOT NULL,
           PRIMARY KEY(kind, key)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS reboxed_documents_name
           ON reboxed_documents(kind, name COLLATE NOCASE);",
    )?;
    Ok(())
}

/// Replaces the stored osrsreboxed-db documents from a clean checkout at `commit`.
pub(crate) fn rebuild(
    transaction: &Transaction<'_>,
    root: &Path,
    commit: &str,
) -> Result<ReboxedCounts> {
    let commit = validate_checkout(root, commit, "osrsreboxed-db")?;
    let committed_at = git(root, &["show", "-s", "--format=%cI", &commit])?;
    let mut blobs = BTreeMap::new();
    for path in FILES {
        blobs.insert(
            path.to_string(),
            git(root, &["rev-parse", &format!("{commit}:{path}")])?,
        );
    }

    let items: BTreeMap<String, ItemSummary> = read(root, ITEMS)?;
    let npc_shops: BTreeMap<String, NpcShops> = read(root, SHOPS_BY_NPC)?;
    let shops: BTreeMap<String, Shop> = read(root, SHOPS)?;
    let drops: DropsExport = read(root, DROPS)?;
    let shared: BTreeMap<String, SharedTable> = read(root, SUBTABLES)?;
    let masters: BTreeMap<String, SlayerMaster> = read(root, SLAYER)?;
    let interactions: InteractionsExport = read(root, INTERACTIONS)?;
    let dialogue_index: BTreeMap<String, Vec<DialogueCandidate>> = read(root, DIALOGUE_INDEX)?;
    let dialogues = stored_dialogues(read(root, DIALOGUES)?, &dialogue_index)?;

    transaction.execute("DELETE FROM reboxed_documents", [])?;
    let mut insert = transaction
        .prepare("INSERT INTO reboxed_documents(kind, key, name, json) VALUES (?1, ?2, ?3, ?4)")?;
    for (key, mut entry) in npc_shops {
        entry.npc_id = npc_id(&key, SHOPS_BY_NPC)?;
        insert.execute(params![
            "npc_shops",
            key,
            entry.name,
            serde_json::to_string(&entry)?
        ])?;
    }
    let shop_count = shops.len();
    for (key, mut shop) in shops {
        shop.shop = key.clone();
        for item in &mut shop.items {
            item.name = items
                .get(&item.id.to_string())
                .with_context(|| format!("{SHOPS}: {key} stocks item {} with no name", item.id))?
                .name
                .clone();
            item.stock = blank_to_none(item.stock.take());
            item.restock_time = blank_to_none(item.restock_time.take());
        }
        insert.execute(params!["shop", key, key, serde_json::to_string(&shop)?])?;
    }
    for (key, table) in &drops.tables {
        if *key != table.table_id {
            bail!("{DROPS}: table key {key} holds table {}", table.table_id);
        }
        insert.execute(params![
            "drop_table",
            key,
            table.table_name,
            serde_json::to_string(table)?
        ])?;
    }
    let drop_count = drops.npcs.len();
    for (key, npc) in &drops.npcs {
        if npc_id(key, DROPS)? != npc.npc_id {
            bail!("{DROPS}: npc key {key} holds npc {}", npc.npc_id);
        }
        if let Some(missing) = npc
            .tables
            .iter()
            .find(|table| !drops.tables.contains_key(*table))
        {
            bail!("{DROPS}: npc {key} rolls unknown table {missing}");
        }
        let json = serde_json::json!({ "wikiPage": npc.wiki_page, "tables": npc.tables });
        insert.execute(params!["npc_drops", key, npc.name, json.to_string()])?;
    }
    for (key, table) in &shared {
        insert.execute(params![
            "shared_table",
            key,
            table.wiki_label,
            serde_json::to_string(table)?
        ])?;
    }
    let master_count = masters.len();
    for (key, mut master) in masters {
        master.npc_ids = vec![npc_id(&key, SLAYER)?];
        insert.execute(params![
            "slayer_master",
            key,
            master.name,
            serde_json::to_string(&master)?
        ])?;
    }
    for (key, row) in &interactions.npcs {
        if npc_id(key, INTERACTIONS)? != row.npc_id {
            bail!("{INTERACTIONS}: npc key {key} holds npc {}", row.npc_id);
        }
        let stored = StoredInteractions {
            cache_name: row.cache_name.clone(),
            options: menu_options(key, row)?,
        };
        insert.execute(params![
            "npc_interactions",
            key,
            row.name.as_deref().unwrap_or_default(),
            serde_json::to_string(&stored)?
        ])?;
    }
    for (key, candidates) in &dialogue_index {
        let name = interactions
            .npcs
            .get(key)
            .and_then(|row| row.name.as_deref())
            .unwrap_or_default();
        insert.execute(params![
            "npc_dialogues",
            key,
            name,
            serde_json::to_string(candidates)?
        ])?;
    }
    for (title, dialogue) in &dialogues {
        insert.execute(params![
            "dialogue",
            title,
            title,
            serde_json::to_string(dialogue)?
        ])?;
    }
    drop(insert);

    let meta = ReboxedMeta {
        commit,
        committed_at,
        indexed_at: Utc::now().to_rfc3339(),
        drops_generated: drops.meta.generated,
        blobs,
    };
    transaction.execute(
        "INSERT INTO meta(key, value) VALUES ('reboxed', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [serde_json::to_string(&meta)?],
    )?;
    Ok(ReboxedCounts {
        shops: shop_count,
        npc_drops: drop_count,
        slayer_masters: master_count,
        npc_interactions: interactions.npcs.len(),
        dialogue_npcs: dialogue_index.len(),
        dialogues: dialogues.len(),
    })
}

/// The menu options of one `npcs-interactions.json` row, by slot.
fn menu_options(key: &str, row: &InteractionRow) -> Result<Vec<NpcOption>> {
    row.options
        .iter()
        .map(|(slot, option)| {
            let slot = slot
                .parse::<u8>()
                .ok()
                .filter(|slot| (1..=5).contains(slot))
                .with_context(|| format!("{INTERACTIONS}: npc {key} has menu slot {slot:?}"))?;
            if option.trim().is_empty() {
                bail!("{INTERACTIONS}: npc {key} has an empty option in slot {slot}");
            }
            Ok(NpcOption {
                slot,
                option: option.clone(),
            })
        })
        .collect()
}

/// The dialogue records as stored documents, each listing the NPC ids whose index
/// entry names it. Rejects a record that is neither one conversation nor a default
/// with variants, a default or `call` naming nothing, and an index entry naming a
/// page or variant the records lack.
fn stored_dialogues(
    records: BTreeMap<String, DialogueRecord>,
    index: &BTreeMap<String, Vec<DialogueCandidate>>,
) -> Result<BTreeMap<String, StoredDialogue>> {
    let mut dialogues = BTreeMap::new();
    for (title, record) in records {
        let (default, variants) = match (record.steps, record.variants) {
            (Some(steps), None) if record.default.is_none() => (
                Some(FLAT_VARIANT.to_string()),
                vec![(FLAT_VARIANT.to_string(), steps)],
            ),
            (None, Some(Ordered(variants))) => (record.default, variants),
            _ => bail!("{DIALOGUES}: {title:?} needs either steps, or a default and variants"),
        };
        if let Some(default) = &default
            && !variants.iter().any(|(name, _)| name == default)
        {
            bail!("{DIALOGUES}: {title:?} defaults to missing variant {default:?}");
        }
        let mut calls = Vec::new();
        for steps in variants
            .iter()
            .map(|(_, steps)| steps)
            .chain(record.branches.values())
        {
            collect_calls(steps, &mut calls);
        }
        if let Some(missing) = calls
            .iter()
            .find(|branch| !record.branches.contains_key(*branch))
        {
            bail!("{DIALOGUES}: {title:?} calls missing branch {missing:?}");
        }
        dialogues.insert(
            title,
            StoredDialogue {
                default,
                variants,
                branches: record.branches,
                npcs: Vec::new(),
            },
        );
    }
    for (key, candidates) in index {
        let id = npc_id(key, DIALOGUE_INDEX)?;
        for candidate in candidates {
            let dialogue = candidate
                .page
                .strip_prefix("Transcript:")
                .and_then(|title| dialogues.get_mut(title))
                .with_context(|| {
                    format!(
                        "{DIALOGUE_INDEX}: npc {key} names {:?}, which has no dialogue record",
                        candidate.page
                    )
                })?;
            if let Some(missing) = candidate
                .variants
                .iter()
                .find(|variant| !dialogue.variants.iter().any(|(name, _)| name == *variant))
            {
                bail!(
                    "{DIALOGUE_INDEX}: npc {key} names variant {missing:?}, which {:?} lacks",
                    candidate.page
                );
            }
            dialogue.npcs.push((id, candidate.variants.clone()));
        }
    }
    for dialogue in dialogues.values_mut() {
        dialogue.npcs.sort_by_key(|(id, _)| *id);
    }
    Ok(dialogues)
}

/// Pushes the branch id of every `call` step in `steps`, nested ones included.
fn collect_calls(steps: &[Value], calls: &mut Vec<String>) {
    for step in steps {
        if step["type"] == "call" {
            calls.push(step["branch"].as_str().unwrap_or_default().to_string());
        }
        for nested in ["steps", "options"] {
            if let Some(nested) = step[nested].as_array() {
                collect_calls(nested, calls);
            }
        }
    }
}

fn read<T: DeserializeOwned>(root: &Path, path: &str) -> Result<T> {
    let text = fs::read_to_string(root.join(path)).with_context(|| format!("read {path}"))?;
    serde_json::from_str(&text).with_context(|| format!("decode {path}"))
}

fn npc_id(key: &str, path: &str) -> Result<u32> {
    key.parse()
        .with_context(|| format!("{path}: key {key:?} is not an NPC id"))
}

fn blank_to_none(amount: Option<Amount>) -> Option<Amount> {
    amount.filter(|amount| !matches!(amount, Amount::Text(text) if text.trim().is_empty()))
}

/// Shops opened by the NPC `npc` (an id or exact case-insensitive name), or the shop
/// named `shop` (exact, else every shop whose name contains it).
pub(crate) fn shop_stock(
    connection: &Connection,
    npc: Option<&str>,
    shop: Option<&str>,
) -> Result<ShopStockOutput> {
    let meta = meta(connection)?;
    let npc = npc.map(str::trim).filter(|npc| !npc.is_empty());
    let shop = shop.map(str::trim).filter(|shop| !shop.is_empty());
    let mut warnings = Vec::new();
    let (npcs, names) = match (npc, shop) {
        (Some(npc), None) => {
            let npcs = documents::<NpcShops>(connection, "npc_shops", npc)?;
            if npcs.is_empty() {
                bail!(
                    "No shopkeeper NPC matches {npc:?}.{}",
                    suggest(connection, "npc_shops", npc)?
                );
            }
            let names = npcs
                .iter()
                .flat_map(|entry| entry.shops.iter().map(|opener| opener.shop_name.clone()))
                .collect::<BTreeSet<_>>();
            (npcs, names)
        }
        (None, Some(shop)) => {
            let mut names = document_keys(connection, "shop", shop)?;
            if names.is_empty() {
                names = connection
                    .prepare(
                        "SELECT key FROM reboxed_documents WHERE kind = 'shop' AND instr(lower(name), lower(?1)) > 0 ORDER BY key",
                    )?
                    .query_map([shop], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
            }
            if names.is_empty() {
                bail!("No shop name contains {shop:?}.");
            }
            (Vec::new(), names.into_iter().collect())
        }
        _ => bail!("Provide either a shopkeeper NPC (id or name) or a shop name, not both."),
    };
    let mut shops = Vec::new();
    for name in &names {
        match document::<Shop>(connection, "shop", name)? {
            Some(shop) => shops.push(shop),
            None => warnings.push(format!("No stock is recorded for shop {name:?}.")),
        }
    }
    let mut files = vec![SHOPS];
    if npc.is_some() {
        files.insert(0, SHOPS_BY_NPC);
    }
    Ok(ShopStockOutput {
        npcs,
        shops,
        warnings,
        provenance: provenance(&meta, &files),
    })
}

/// The drop tables of the NPC `npc` (an id, or every NPC with that exact
/// case-insensitive name), grouping NPC ids that roll the same tables.
pub(crate) fn npc_drops(connection: &Connection, npc: &str) -> Result<NpcDropsOutput> {
    let meta = meta(connection)?;
    let npc = npc.trim();
    if npc.is_empty() {
        bail!("An NPC id or name is required.");
    }
    let rows = rows(connection, "npc_drops", npc)?;
    if rows.is_empty() {
        bail!(
            "No NPC with drop tables matches {npc:?}.{}",
            suggest(connection, "npc_drops", npc)?
        );
    }
    let mut groups: Vec<NpcDropGroup> = Vec::new();
    for (key, name, json) in rows {
        let record: serde_json::Value = serde_json::from_str(&json)?;
        let wiki_page = record["wikiPage"].as_str().unwrap_or_default().to_string();
        let tables = serde_json::from_value::<Vec<String>>(record["tables"].clone())?;
        let id = npc_id(&key, DROPS)?;
        match groups.iter_mut().find(|group| {
            group.name == name && group.wiki_page == wiki_page && group.tables == tables
        }) {
            Some(group) => group.npc_ids.push(id),
            None => groups.push(NpcDropGroup {
                npc_ids: vec![id],
                name,
                wiki_page,
                tables,
            }),
        }
    }
    let table_ids = groups
        .iter()
        .flat_map(|group| group.tables.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut tables = Vec::new();
    for id in &table_ids {
        tables.push(
            document::<DropTable>(connection, "drop_table", id)?
                .with_context(|| format!("drop table {id} is missing; rerun reboxed-index"))?,
        );
    }
    let mut warnings = Vec::new();
    let mut shared_names = BTreeSet::new();
    let mut pending = tables
        .iter()
        .flat_map(|table| table.entries.iter().chain(&table.tertiary))
        .filter_map(|entry| entry.shared_table.clone())
        .collect::<Vec<_>>();
    let mut shared_tables = Vec::new();
    while let Some(name) = pending.pop() {
        if !shared_names.insert(name.clone()) {
            continue;
        }
        match document::<SharedTable>(connection, "shared_table", &name)? {
            Some(table) => {
                pending.extend(table.entries.iter().filter_map(|entry| entry.shared_table.clone()));
                shared_tables.push(table);
            }
            None if name.is_empty() => warnings.push(
                "Some entries roll a shared table the Wiki did not name (sharedTable \"\"); check their section on the monster's Wiki page."
                    .to_string(),
            ),
            None => warnings.push(format!("Shared table {name:?} is not in the export.")),
        }
    }
    shared_tables.sort_by(|left, right| left.name.cmp(&right.name));
    let mut files = vec![DROPS];
    if !shared_tables.is_empty() {
        files.push(SUBTABLES);
    }
    Ok(NpcDropsOutput {
        npcs: groups,
        tables,
        shared_tables,
        warnings,
        provenance: provenance(&meta, &files),
    })
}

/// Slayer masters by `master` (an NPC id or exact case-insensitive name) and/or their
/// tasks whose name, slug, or NPC names contain `task`.
pub(crate) fn slayer_tasks(
    connection: &Connection,
    master: Option<&str>,
    task: Option<&str>,
) -> Result<SlayerTasksOutput> {
    let meta = meta(connection)?;
    let master = master.map(str::trim).filter(|master| !master.is_empty());
    let task = task
        .map(str::trim)
        .filter(|task| !task.is_empty())
        .map(str::to_lowercase);
    let found = match master {
        Some(master) => documents::<SlayerMaster>(connection, "slayer_master", master)?,
        None if task.is_some() => connection
            .prepare("SELECT json FROM reboxed_documents WHERE kind = 'slayer_master' ORDER BY CAST(key AS INTEGER)")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|json| Ok(serde_json::from_str(&json?)?))
            .collect::<Result<Vec<SlayerMaster>>>()?,
        None => bail!(
            "Provide a slayer master (NPC id or name) and/or a task.{}",
            suggest(connection, "slayer_master", "")?
        ),
    };
    if let Some(master) = master
        && found.is_empty()
    {
        bail!(
            "No slayer master matches {master:?}.{}",
            suggest(connection, "slayer_master", master)?
        );
    }
    let mut masters: Vec<SlayerMaster> = Vec::new();
    for mut entry in found {
        entry.total_weight = entry.tasks.iter().map(|task| task.weight).sum();
        match masters
            .iter_mut()
            .find(|master| master.name == entry.name && master.tasks == entry.tasks)
        {
            Some(master) => master.npc_ids.extend(entry.npc_ids),
            None => masters.push(entry),
        }
    }
    if let Some(task) = &task {
        for master in &mut masters {
            master.tasks.retain(|candidate| {
                candidate.name.to_lowercase().contains(task.as_str())
                    || candidate.slug.contains(task.as_str())
                    || candidate
                        .npc_names
                        .iter()
                        .any(|name| name.contains(task.as_str()))
            });
        }
        masters.retain(|master| !master.tasks.is_empty());
    }
    let mut warnings = Vec::new();
    if let Some(task) = &task
        && masters.is_empty()
    {
        warnings.push(format!(
            "No slayer task's name, slug, or NPC names contain {task:?}."
        ));
    }
    Ok(SlayerTasksOutput {
        masters,
        warnings,
        provenance: provenance(&meta, &[SLAYER]),
    })
}

/// What the NPC `npc` (an id, or every NPC with menu options under that exact
/// case-insensitive name) does: its menu options, dialogue candidates, and shops, and
/// whether drop tables or a slayer list exist, grouping ids that share all of them.
pub(crate) fn npc_interactions(
    connection: &Connection,
    npc: &str,
) -> Result<NpcInteractionsOutput> {
    let meta = meta(connection)?;
    let npc = npc.trim();
    if npc.is_empty() {
        bail!("An NPC id or name is required.");
    }
    let keys = if npc.bytes().all(|byte| byte.is_ascii_digit()) {
        vec![npc.to_string()]
    } else {
        document_keys(connection, "npc_interactions", npc)?
    };
    if keys.is_empty() {
        bail!(
            "No NPC with menu options is named {npc:?}.{}",
            suggest(connection, "npc_interactions", npc)?
        );
    }
    let mut groups: Vec<NpcInteractions> = Vec::new();
    let mut used = BTreeSet::new();
    for key in keys {
        let id: u32 = key
            .parse()
            .with_context(|| format!("{key:?} is not an NPC id"))?;
        let interactions = rows(connection, "npc_interactions", &key)?.pop();
        let dialogues: Vec<DialogueCandidate> =
            document(connection, "npc_dialogues", &key)?.unwrap_or_default();
        let shops = document::<NpcShops>(connection, "npc_shops", &key)?;
        let drops = rows(connection, "npc_drops", &key)?.pop();
        let slayer_master = document_exists(connection, "slayer_master", &key)?;
        for (present, file) in [
            (interactions.is_some(), INTERACTIONS),
            (!dialogues.is_empty(), DIALOGUE_INDEX),
            (shops.is_some(), SHOPS_BY_NPC),
            (drops.is_some(), DROPS),
            (slayer_master, SLAYER),
        ] {
            if present {
                used.insert(file);
            }
        }
        if interactions.is_none()
            && dialogues.is_empty()
            && shops.is_none()
            && drops.is_none()
            && !slayer_master
        {
            bail!(
                "NPC id {id} has no menu options, dialogue, shops, drop tables, or slayer tasks in the export."
            );
        }
        let (name, stored) = match interactions {
            Some((_, name, json)) => (
                Some(name).filter(|name| !name.is_empty()),
                Some(serde_json::from_str::<StoredInteractions>(&json)?),
            ),
            None => (None, None),
        };
        let name = name
            .or_else(|| shops.as_ref().map(|entry| entry.name.clone()))
            .or_else(|| drops.as_ref().map(|(_, name, _)| name.clone()));
        let (cache_name, options) = stored.map_or((None, Vec::new()), |stored| {
            (stored.cache_name, stored.options)
        });
        let shops = shops.map(|entry| entry.shops).unwrap_or_default();
        let drops = drops.is_some();
        let npc = NpcRef { id, cache_name };
        match groups.iter_mut().find(|group| {
            group.name == name
                && group.options == options
                && group.dialogues == dialogues
                && group.shops == shops
                && group.drops == drops
                && group.slayer_master == slayer_master
        }) {
            Some(group) => group.ids.push(npc),
            None => groups.push(NpcInteractions {
                ids: vec![npc],
                name,
                options,
                dialogues,
                shops,
                drops,
                slayer_master,
            }),
        }
    }
    let files = FILES
        .into_iter()
        .filter(|file| used.contains(file))
        .collect::<Vec<_>>();
    let mut provenance = provenance(&meta, &files);
    provenance.attribution = "osrsreboxed-db contributors; menu options: Jagex game-cache NPC definitions; dialogue pages, shops, drops, and slayer tasks: Old School RuneScape Wiki contributors".to_string();
    provenance.license = format!(
        "{} for the Wiki-derived fields; menu options are Jagex game-cache data with no license declared",
        crate::CONTENT_LICENSE
    );
    Ok(NpcInteractionsOutput {
        npcs: groups,
        warnings: Vec::new(),
        provenance,
    })
}

/// One conversation of the transcript `page` (its title with or without
/// `Transcript:`, or its Wiki URL): `variant`, else the export's default, with the
/// shared branches it calls and the NPC ids whose index entry lists it.
pub(crate) fn npc_dialogue(
    connection: &Connection,
    page: &str,
    variant: Option<&str>,
) -> Result<NpcDialogueOutput> {
    let meta = meta(connection)?;
    let title = dialogue_title(connection, page)?;
    let mut dialogue = document::<StoredDialogue>(connection, "dialogue", &title)?
        .with_context(|| format!("the dialogue of {title:?} is missing; rerun reboxed-index"))?;
    let variants = dialogue
        .variants
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    let mut warnings = Vec::new();
    let selected = match variant.map(str::trim).filter(|variant| !variant.is_empty()) {
        Some(wanted) => match variants
            .iter()
            .position(|name| name.eq_ignore_ascii_case(wanted))
        {
            Some(position) => Some(position),
            None if variants.is_empty() => {
                bail!("Transcript:{title} has no conversations in the export.")
            }
            None => bail!(
                "Transcript:{title} has no variant {wanted:?}. Variants: {}.",
                variants.join(", ")
            ),
        },
        None => {
            let position = dialogue
                .default
                .as_ref()
                .and_then(|default| variants.iter().position(|name| name == default));
            if position.is_none() {
                warnings.push(if variants.is_empty() {
                    "The export records no conversation for this page.".to_string()
                } else {
                    format!(
                        "This page has no default conversation (each is post-quest or conditional); pass a variant: {}.",
                        variants.join(", ")
                    )
                });
            }
            position
        }
    };
    let (variant, steps) = match selected {
        Some(position) => {
            let (name, steps) = dialogue.variants.swap_remove(position);
            (Some(name), steps)
        }
        None => (None, Vec::new()),
    };
    let mut branches = BTreeMap::new();
    let mut pending = Vec::new();
    collect_calls(&steps, &mut pending);
    while let Some(id) = pending.pop() {
        if let Some(branch) = dialogue.branches.remove(&id) {
            collect_calls(&branch, &mut pending);
            branches.insert(id, branch);
        }
    }
    let npc_ids = variant.as_ref().map_or_else(Vec::new, |variant| {
        dialogue
            .npcs
            .iter()
            .filter(|(_, variants)| variants.contains(variant))
            .map(|(id, _)| *id)
            .collect()
    });
    let mut files = vec![DIALOGUES];
    if !npc_ids.is_empty() {
        files.push(DIALOGUE_INDEX);
    }
    let mut provenance = provenance(&meta, &files);
    provenance.attribution = DIALOGUE_ATTRIBUTION.to_string();
    Ok(NpcDialogueOutput {
        page: format!("Transcript:{title}"),
        variants,
        default: dialogue.default,
        variant,
        npc_ids,
        steps,
        branches,
        warnings,
        provenance,
    })
}

/// The stored title of the transcript `page`: exact, else the one title equal to it
/// ignoring case.
fn dialogue_title(connection: &Connection, page: &str) -> Result<String> {
    let normalized = crate::wikitext::normalize_title(page);
    let title = match normalized.get(..11) {
        Some(prefix) if prefix.eq_ignore_ascii_case("Transcript:") => normalized[11..].trim(),
        _ => normalized.as_str(),
    };
    if title.is_empty() {
        bail!("A transcript page title is required.");
    }
    if document_exists(connection, "dialogue", title)? {
        return Ok(title.to_string());
    }
    let mut titles: Vec<String> = connection
        .prepare(
            "SELECT key FROM reboxed_documents
             WHERE kind = 'dialogue' AND name = ?1 COLLATE NOCASE ORDER BY key",
        )?
        .query_map([title], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match titles.len() {
        0 => bail!(
            "osrsreboxed-db has no dialogue for Transcript:{title}.{}",
            suggest(connection, "dialogue", title)?
        ),
        1 => Ok(titles.remove(0)),
        _ => bail!(
            "Transcript:{title} matches pages that differ only by case: {}.",
            titles.join(", ")
        ),
    }
}

fn meta(connection: &Connection) -> Result<ReboxedMeta> {
    let json: Option<String> = connection
        .query_row("SELECT value FROM meta WHERE key = 'reboxed'", [], |row| {
            row.get(0)
        })
        .optional()
        .context("read osrsreboxed-db metadata")?;
    let json = json.context(
        "this database has no osrsreboxed-db data; run `reboxed-index --database <wiki.sqlite> --reboxed-dir <checkout> --reboxed-commit <sha>`",
    )?;
    Ok(serde_json::from_str(&json)?)
}

fn provenance(meta: &ReboxedMeta, files: &[&str]) -> Provenance {
    Provenance {
        sources: files
            .iter()
            .map(|path| SourceRef {
                kind: "dataset".to_string(),
                title: format!("osrsreboxed-db {path}"),
                url: format!("{ORIGIN}/blob/{}/{path}", meta.commit),
                revision_id: None,
                revision_url: format!("{ORIGIN}/commit/{}", meta.commit),
                fetched_at: meta.indexed_at.clone(),
            })
            .collect(),
        attribution: "osrsreboxed-db contributors, from Old School RuneScape Wiki contributors"
            .to_string(),
        license: crate::CONTENT_LICENSE.to_string(),
        license_url: crate::CONTENT_LICENSE_URL.to_string(),
        transformed: true,
        snapshot_date: meta.committed_at.get(..10).unwrap_or("unknown").to_string(),
    }
}

/// `(key, name, json)` of the `kind` documents a lookup names: one id, or every
/// document with that exact case-insensitive name.
fn rows(
    connection: &Connection,
    kind: &str,
    lookup: &str,
) -> Result<Vec<(String, String, String)>> {
    let sql = if lookup.bytes().all(|byte| byte.is_ascii_digit()) {
        "SELECT key, name, json FROM reboxed_documents WHERE kind = ?1 AND key = ?2"
    } else {
        "SELECT key, name, json FROM reboxed_documents WHERE kind = ?1 AND name = ?2 COLLATE NOCASE
         ORDER BY CAST(key AS INTEGER), key"
    };
    Ok(connection
        .prepare(sql)?
        .query_map(params![kind, lookup], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn documents<T: DeserializeOwned>(
    connection: &Connection,
    kind: &str,
    lookup: &str,
) -> Result<Vec<T>> {
    rows(connection, kind, lookup)?
        .into_iter()
        .map(|(_, _, json)| Ok(serde_json::from_str(&json)?))
        .collect()
}

fn document_keys(connection: &Connection, kind: &str, lookup: &str) -> Result<Vec<String>> {
    Ok(rows(connection, kind, lookup)?
        .into_iter()
        .map(|(key, _, _)| key)
        .collect())
}

fn document<T: DeserializeOwned>(
    connection: &Connection,
    kind: &str,
    key: &str,
) -> Result<Option<T>> {
    connection
        .query_row(
            "SELECT json FROM reboxed_documents WHERE kind = ?1 AND key = ?2",
            params![kind, key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|json| Ok(serde_json::from_str(&json)?))
        .transpose()
}

fn document_exists(connection: &Connection, kind: &str, key: &str) -> Result<bool> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM reboxed_documents WHERE kind = ?1 AND key = ?2",
            params![kind, key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// ` Names containing it: …`, listing a few `kind` names that contain `lookup`.
fn suggest(connection: &Connection, kind: &str, lookup: &str) -> Result<String> {
    let names: Vec<String> = connection
        .prepare(
            "SELECT DISTINCT name FROM reboxed_documents
             WHERE kind = ?1 AND instr(lower(name), lower(?2)) > 0
             ORDER BY name LIMIT ?3",
        )?
        .query_map(params![kind, lookup, SUGGESTIONS as i64], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(if names.is_empty() {
        String::new()
    } else if lookup.is_empty() {
        format!(" Known: {}.", names.join(", "))
    } else {
        format!(" Names containing it: {}.", names.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        create_schema(&connection).unwrap();
        let meta = ReboxedMeta {
            commit: "1".repeat(40),
            committed_at: "2026-09-22T20:56:40+00:00".to_string(),
            indexed_at: "2026-09-24T00:00:00+00:00".to_string(),
            drops_generated: "2026-09-15".to_string(),
            blobs: BTreeMap::new(),
        };
        connection
            .execute(
                "INSERT INTO meta(key, value) VALUES ('reboxed', ?1)",
                [serde_json::to_string(&meta).unwrap()],
            )
            .unwrap();
        connection
    }

    fn insert(connection: &Connection, kind: &str, key: &str, name: &str, json: &str) {
        connection
            .execute(
                "INSERT INTO reboxed_documents(kind, key, name, json) VALUES (?1, ?2, ?3, ?4)",
                params![kind, key, name, json],
            )
            .unwrap();
    }

    #[test]
    fn drops_group_npcs_by_their_tables_and_pull_in_nested_shared_tables() {
        let connection = database();
        insert(
            &connection,
            "npc_drops",
            "3029",
            "Goblin",
            r#"{"wikiPage":"Goblin","tables":["goblin"]}"#,
        );
        insert(
            &connection,
            "npc_drops",
            "3030",
            "Goblin",
            r#"{"wikiPage":"Goblin","tables":["goblin"]}"#,
        );
        insert(
            &connection,
            "npc_drops",
            "3031",
            "Goblin",
            r#"{"wikiPage":"Goblin","tables":["goblin_armed"]}"#,
        );
        let table = |id: &str| {
            format!(
                r#"{{"tableId":"{id}","label":"Drops","tableName":"{id}","wikiPage":"Goblin","mainMaxRoll":128,
                   "entries":[{{"itemId":526,"name":"Bones","quantity":[1,1],"always":true}},
                              {{"sharedTable":"rareDrop","weight":1,"outOf":128}}]}}"#
            )
        };
        insert(
            &connection,
            "drop_table",
            "goblin",
            "goblin",
            &table("goblin"),
        );
        insert(
            &connection,
            "drop_table",
            "goblin_armed",
            "goblin_armed",
            &table("goblin_armed"),
        );
        insert(
            &connection,
            "shared_table",
            "rareDrop",
            "rare drop table",
            r#"{"name":"rareDrop","wikiLabel":"rare drop table","wikiPage":"Drop table","entries":[{"sharedTable":"gem","rarityRaw":"20/128"}]}"#,
        );
        insert(
            &connection,
            "shared_table",
            "gem",
            "gem drop table",
            r#"{"name":"gem","wikiLabel":"gem drop table","wikiPage":"Drop table","entries":[{"itemId":1623,"name":"Uncut sapphire","rarityRaw":"32/128"}]}"#,
        );

        let output = npc_drops(&connection, "goblin").unwrap();
        assert_eq!(
            output
                .npcs
                .iter()
                .map(|group| (group.npc_ids.clone(), group.tables.clone()))
                .collect::<Vec<_>>(),
            [
                (vec![3029, 3030], vec!["goblin".to_string()]),
                (vec![3031], vec!["goblin_armed".to_string()]),
            ]
        );
        assert_eq!(output.tables.len(), 2);
        assert_eq!(
            output
                .shared_tables
                .iter()
                .map(|table| table.name.as_str())
                .collect::<Vec<_>>(),
            ["gem", "rareDrop"],
            "the gem table is reached through the rare drop table"
        );
        assert_eq!(
            npc_drops(&connection, "3031").unwrap().npcs[0].npc_ids,
            [3031]
        );
        let error = npc_drops(&connection, "gob").unwrap_err().to_string();
        assert!(error.contains("Goblin"), "{error}");
    }

    #[test]
    fn shops_resolve_by_shopkeeper_or_shop_name() {
        let connection = database();
        insert(
            &connection,
            "npc_shops",
            "2817",
            "Shop keeper",
            r#"{"npcId":2817,"name":"Shop keeper","shops":[{"shopName":"Al Kharid General Store","option":"Trade","optionSlot":3,"optionSource":"click"}]}"#,
        );
        insert(
            &connection,
            "shop",
            "Al Kharid General Store",
            "Al Kharid General Store",
            r#"{"shop":"Al Kharid General Store","pricing":{"sellsAt":1300,"buysAt":400,"changePer":30,"currency":"coins"},
               "owners":[],"items":[{"id":1931,"name":"Pot","stock":5,"restockTime":"N/A"},{"id":590,"name":"Tinderbox","stock":"infinite","restockTime":null}]}"#,
        );

        let by_npc = shop_stock(&connection, Some("2817"), None).unwrap();
        assert_eq!(by_npc.npcs[0].shops[0].option_slot, Some(3));
        assert_eq!(
            by_npc.shops[0].items[1].stock,
            Some(Amount::Text("infinite".to_string()))
        );
        let by_name = shop_stock(&connection, Some("shop KEEPER"), None).unwrap();
        assert_eq!(by_name.shops.len(), 1);
        let by_part = shop_stock(&connection, None, Some("al kharid")).unwrap();
        assert_eq!(by_part.shops[0].shop, "Al Kharid General Store");
        assert!(shop_stock(&connection, Some("2817"), Some("x")).is_err());
    }

    #[test]
    fn slayer_masters_sharing_a_list_merge_and_tasks_filter_across_masters() {
        let connection = database();
        let master = |name: &str, weight: u32| {
            format!(
                r#"{{"npcIds":[],"name":"{name}","dialogue":"{name}","tasks":[
                    {{"slug":"abyssal-demon","name":"Abyssal demon","quantity":[40,90],"extendedQuantity":null,"slayerLevel":85,"combatLevel":85,"weight":{weight},"npcNames":["abyssal demon"]}},
                    {{"slug":"ankou","name":"Ankou","quantity":[25,35],"extendedQuantity":[91,150],"slayerLevel":0,"combatLevel":40,"weight":8,"npcNames":["ankou","dark ankou"]}}]}}"#
            )
        };
        insert(
            &connection,
            "slayer_master",
            "6797",
            "Nieve",
            &master("Nieve", 9).replace("\"npcIds\":[]", "\"npcIds\":[6797]"),
        );
        insert(
            &connection,
            "slayer_master",
            "7108",
            "Nieve",
            &master("Nieve", 9).replace("\"npcIds\":[]", "\"npcIds\":[7108]"),
        );
        insert(
            &connection,
            "slayer_master",
            "403",
            "Vannaka",
            &master("Vannaka", 5).replace("\"npcIds\":[]", "\"npcIds\":[403]"),
        );

        let nieve = slayer_tasks(&connection, Some("nieve"), None).unwrap();
        assert_eq!(nieve.masters.len(), 1);
        assert_eq!(nieve.masters[0].npc_ids, [6797, 7108]);
        assert_eq!(nieve.masters[0].total_weight, 17);

        let demons = slayer_tasks(&connection, None, Some("ABYSSAL")).unwrap();
        assert_eq!(
            demons
                .masters
                .iter()
                .map(|master| (
                    master.name.as_str(),
                    master.tasks.len(),
                    master.tasks[0].weight,
                    master.total_weight
                ))
                .collect::<Vec<_>>(),
            [("Vannaka", 1, 5, 13), ("Nieve", 1, 9, 17)],
            "a task filter keeps each master's full weight total"
        );
        assert!(
            slayer_tasks(&connection, None, None)
                .unwrap_err()
                .to_string()
                .contains("Nieve")
        );
    }

    #[test]
    fn dialogue_exports_keep_page_order_and_reject_broken_references() {
        let records =
            |json: &str| serde_json::from_str::<BTreeMap<String, DialogueRecord>>(json).unwrap();
        let index = |json: &str| {
            serde_json::from_str::<BTreeMap<String, Vec<DialogueCandidate>>>(json).unwrap()
        };
        let dialogues = stored_dialogues(
            records(
                r#"{"Cook": {"steps": [{"npc": "Hello."}]},
                    "Quest": {"default": "starting-off",
                              "variants": {"starting-off": [{"type": "call", "branch": "b1"}], "again": []},
                              "branches": {"b1": [{"player": "Yes."}]}}}"#,
            ),
            &index(
                r#"{"12": [{"page": "Transcript:Quest", "variants": ["again", "starting-off"]}],
                    "9": [{"page": "Transcript:Cook", "variants": ["standard-dialogue"]},
                          {"page": "Transcript:Quest", "variants": ["starting-off"]}]}"#,
            ),
        )
        .unwrap();
        assert_eq!(
            dialogues["Cook"].default.as_deref(),
            Some(FLAT_VARIANT),
            "a page kept as one conversation is its standard-dialogue default"
        );
        let quest = &dialogues["Quest"];
        assert_eq!(
            quest
                .variants
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["starting-off", "again"],
            "variants keep page order"
        );
        assert_eq!(
            quest.npcs,
            [
                (9, vec!["starting-off".to_string()]),
                (12, vec!["again".to_string(), "starting-off".to_string()])
            ],
            "index entries by numeric id"
        );

        for (json, error) in [
            (
                r#"{"Quest": {"default": "gone", "variants": {"a": []}}}"#,
                "defaults to missing variant",
            ),
            (
                r#"{"Quest": {"steps": [{"type": "choice", "options": [{"text": "Hi", "steps": [{"type": "call", "branch": "b9"}]}]}]}}"#,
                "calls missing branch \"b9\"",
            ),
            (
                r#"{"Quest": {"steps": [], "default": null, "variants": {}}}"#,
                "needs either steps",
            ),
        ] {
            let message = stored_dialogues(records(json), &BTreeMap::new())
                .unwrap_err()
                .to_string();
            assert!(message.contains(error), "{message}");
        }
        for (entries, error) in [
            (
                r#"{"1": [{"page": "Transcript:Nope", "variants": []}]}"#,
                "has no dialogue record",
            ),
            (
                r#"{"1": [{"page": "Transcript:Quest", "variants": ["later"]}]}"#,
                "names variant \"later\"",
            ),
        ] {
            let message = stored_dialogues(
                records(r#"{"Quest": {"default": null, "variants": {"a": []}}}"#),
                &index(entries),
            )
            .unwrap_err()
            .to_string();
            assert!(message.contains(error), "{message}");
        }
    }

    #[test]
    fn interactions_group_same_name_ids_and_link_what_they_open() {
        let connection = database();
        let pickpocket = r#"[{"slot":2,"option":"Attack"},{"slot":3,"option":"Pickpocket"}]"#;
        for (key, cache_name) in [("3", "guard_a"), ("10", "guard_b")] {
            insert(
                &connection,
                "npc_interactions",
                key,
                "Guard",
                &format!(r#"{{"cacheName":"{cache_name}","options":{pickpocket}}}"#),
            );
            insert(
                &connection,
                "npc_drops",
                key,
                "Guard",
                r#"{"wikiPage":"Guard","tables":[]}"#,
            );
        }
        insert(
            &connection,
            "npc_interactions",
            "7",
            "GUARD",
            r#"{"cacheName":"guard_shop","options":[{"slot":1,"option":"Talk-to"},{"slot":3,"option":"Trade"}]}"#,
        );
        insert(
            &connection,
            "npc_shops",
            "7",
            "Guard",
            r#"{"npcId":7,"name":"Guard","shops":[{"shopName":"Guard Shop","option":"Trade","optionSlot":3,"optionSource":"click"}]}"#,
        );
        insert(
            &connection,
            "npc_dialogues",
            "7",
            "GUARD",
            r#"[{"page":"Transcript:Guard","variants":["standard-dialogue"]}]"#,
        );
        insert(
            &connection,
            "npc_dialogues",
            "99",
            "",
            r#"[{"page":"Transcript:Some quest","variants":["cutscene"]}]"#,
        );

        let guards = npc_interactions(&connection, "guard").unwrap();
        assert_eq!(
            guards
                .npcs
                .iter()
                .map(|group| group.ids.iter().map(|npc| npc.id).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            [vec![3, 10], vec![7]],
            "ids with the same options and data share a group"
        );
        assert_eq!(guards.npcs[0].ids[1].cache_name.as_deref(), Some("guard_b"));
        assert!(guards.npcs[0].drops && guards.npcs[0].shops.is_empty());
        assert_eq!(guards.npcs[1].options[1].option, "Trade");
        assert_eq!(guards.npcs[1].shops[0].option_slot, Some(3));
        assert_eq!(guards.npcs[1].dialogues[0].page, "Transcript:Guard");

        let silent = npc_interactions(&connection, "99").unwrap();
        assert!(
            silent.npcs[0].options.is_empty() && silent.npcs[0].name.is_none(),
            "an id found only in the dialogue index has no menu options"
        );
        assert_eq!(silent.npcs[0].dialogues[0].variants, ["cutscene"]);

        for (lookup, error) in [
            ("Gaurd", "No NPC with menu options is named"),
            ("5", "NPC id 5 has no"),
        ] {
            let message = npc_interactions(&connection, lookup)
                .unwrap_err()
                .to_string();
            assert!(message.contains(error), "{message}");
        }
    }

    #[test]
    fn dialogue_pages_resolve_titles_variants_and_called_branches() {
        let connection = database();
        insert(
            &connection,
            "dialogue",
            "Cook's Assistant",
            "Cook's Assistant",
            r#"{"default":"starting-off","variants":[
                 ["starting-off",[{"type":"choice","options":[{"text":"Yes.","steps":[{"type":"call","branch":"b1"}]}]}]],
                 ["talking-again",[{"npc":"Thanks!"}]]],
               "branches":{"b1":[{"type":"call","branch":"b2"}],"b2":[{"player":"Yes."}],"b3":[{"player":"Unused."}]},
               "npcs":[[9,["talking-again"]],[4626,["starting-off","talking-again"]]]}"#,
        );
        insert(
            &connection,
            "dialogue",
            "Post quest",
            "Post quest",
            r#"{"default":null,"variants":[["after",[{"npc":"Done."}]]]}"#,
        );
        for title in ["Guard (Courthouse)", "Guard (courthouse)"] {
            insert(
                &connection,
                "dialogue",
                title,
                title,
                r#"{"default":null,"variants":[]}"#,
            );
        }

        let opening = npc_dialogue(&connection, "transcript:cook's_assistant", None).unwrap();
        assert_eq!(opening.page, "Transcript:Cook's Assistant");
        assert_eq!(
            opening.variant.as_deref(),
            Some("starting-off"),
            "the default plays when no variant is given"
        );
        assert_eq!(
            opening.branches.keys().collect::<Vec<_>>(),
            ["b1", "b2"],
            "every branch the conversation reaches through calls, and no other"
        );
        assert_eq!(opening.npc_ids, [4626]);

        let later = npc_dialogue(&connection, "Cook's Assistant", Some("Talking-Again")).unwrap();
        assert_eq!(later.variant.as_deref(), Some("talking-again"));
        assert_eq!(later.npc_ids, [9, 4626]);
        assert!(later.branches.is_empty());
        let unknown = npc_dialogue(&connection, "Cook's Assistant", Some("finale"))
            .unwrap_err()
            .to_string();
        assert!(
            unknown.contains("Variants: starting-off, talking-again"),
            "{unknown}"
        );

        let post = npc_dialogue(&connection, "Post quest", None).unwrap();
        assert!(post.variant.is_none() && post.steps.is_empty());
        assert!(
            post.warnings[0].contains("pass a variant: after"),
            "{:?}",
            post.warnings
        );

        let ambiguous = npc_dialogue(&connection, "guard (COURTHOUSE)", None)
            .unwrap_err()
            .to_string();
        assert!(ambiguous.contains("differ only by case"), "{ambiguous}");
        assert_eq!(
            npc_dialogue(&connection, "Guard (courthouse)", None)
                .unwrap()
                .page,
            "Transcript:Guard (courthouse)"
        );
    }
}
