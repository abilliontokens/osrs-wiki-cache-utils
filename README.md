# osrs-wiki-cache-utils

## About

Search the Old School RuneScape Wiki, decoded game cache, RuneLite, Plugin Hub,
and Microbot source entirely offline. Point it at a game-server checkout and
RSProx packet captures, and it also searches that server's own caches and
gamevals and the packets you recorded from the live game.

Unlike `rg`, this tool understands Wiki sections, nested tables, tabs, titles,
and redirects. SQLite FTS5 ranks the most useful matching sections and cache
records instead of returning isolated lines from raw files.

Use it from the command line or connect it to an MCP client. No database
server, embedding model, or answer-generating model is required.

## Why Rust?

Rust keeps large snapshot and indexing jobs fast and memory-conscious. The
entire tool ships as one executable with no language runtime to install.

## Quick Start

Download the program and prebuilt Wiki database from the
[latest release](https://github.com/m8aq/osrs-wiki-cache-utils/releases/latest).
No Rust toolchain or indexing is needed.

### macOS (Apple Silicon)

```sh
mkdir -p "$HOME/Documents/osrs" && cd "$HOME/Documents/osrs"
BASE=https://github.com/m8aq/osrs-wiki-cache-utils/releases/latest/download
curl -fL "$BASE/osrs-wiki-cache-utils-v0.3.0-aarch64-apple-darwin" -o osrs-wiki-cache-utils
curl -fLO "$BASE/wiki.sqlite"
chmod +x osrs-wiki-cache-utils
```

### Linux (x86-64)

```sh
mkdir -p "$HOME/Documents/osrs" && cd "$HOME/Documents/osrs"
BASE=https://github.com/m8aq/osrs-wiki-cache-utils/releases/latest/download
curl -fL "$BASE/osrs-wiki-cache-utils-v0.3.0-x86_64-unknown-linux-musl" -o osrs-wiki-cache-utils
curl -fLO "$BASE/wiki.sqlite"
chmod +x osrs-wiki-cache-utils
```

### Windows (64-bit PowerShell)

```powershell
New-Item -ItemType Directory -Force "$HOME\Documents\osrs" | Out-Null
Set-Location "$HOME\Documents\osrs"
$base = "https://github.com/m8aq/osrs-wiki-cache-utils/releases/latest/download"
Invoke-WebRequest "$base/osrs-wiki-cache-utils-v0.3.0-x86_64-pc-windows-msvc.exe" -OutFile osrs-wiki-cache-utils.exe
Invoke-WebRequest "$base/wiki.sqlite" -OutFile wiki.sqlite
```

## Search

Run this from the download directory:

```sh
./osrs-wiki-cache-utils search --database wiki.sqlite \
  "Blast Furnace coal bag ice gloves"
```

On Windows, replace `./osrs-wiki-cache-utils` with
`.\osrs-wiki-cache-utils.exe`.

Search uses words, titles, IDs, and symbols rather than generated embeddings.
Short, distinctive queries work best.

### Search the game cache

On macOS or Linux, download the optional cache database and search it:

```sh
curl -fLO "$BASE/cache.sqlite"

./osrs-wiki-cache-utils cache-search \
  --database wiki.sqlite \
  --cache-database cache.sqlite \
  --kind config/obj \
  "abyssal whip"
```

On Windows PowerShell:

```powershell
Invoke-WebRequest "$base/cache.sqlite" -OutFile cache.sqlite
.\osrs-wiki-cache-utils.exe cache-search --database wiki.sqlite --cache-database cache.sqlite --kind config/obj "abyssal whip"
```

The cache index covers decoded configs, defaults, interfaces, scripts, and
symbols. It does not include binary assets such as maps, models, sprites, or
audio.

### Search RuneLite, Plugin Hub, and Microbot code

Download the optional code database, then search all indexed Java source or one
module or plugin. Plugin Hub kinds use `pluginhub/<internalName>` and Microbot
Hub kinds use `microbothub/<pluginPackage>`:

```sh
curl -fLO "$BASE/runelite-code.sqlite"

./osrs-wiki-cache-utils code-search \
  --database wiki.sqlite \
  --code-database runelite-code.sqlite \
  --kind pluginhub/blast-furnace-trainer \
  "blast furnace"

./osrs-wiki-cache-utils code-search \
  --database wiki.sqlite \
  --code-database runelite-code.sqlite \
  --kind microbothub/pestcontrol \
  "pest control"
```

On Windows PowerShell, download it with:

```powershell
Invoke-WebRequest "$base/runelite-code.sqlite" -OutFile runelite-code.sqlite
```

Use the result's case-sensitive `kind` and `id` with `code-get` to retrieve the
exact source file. Each result set's provenance credits RuneLite and Plugin Hub
authors, Microbot authors, or both, depending on which sources it contains.

### Search gamevals

`cache-index` also stores the dump's `symbols/**/*.sym` files as gamevals, such
as `npc.king_dragon = 239`, and fills two tables the symbol files lack from the
dump's own records: `spotanim` names from its `config/spot` records, and the
`dbcolumn` entries (`table:column` = `tableid:index`) of every column its
`config/dbtable` definitions declare, including the columns not flagged
`CLIENTSIDE` that `dbcolumn.sym` leaves out (`quest:version` = `0:20`).
Jingles have only `jingle_<id>` placeholders there, so `gameval-index` adds
their names from a pinned [mcp-osrs](https://github.com/JayArrowz/mcp-osrs)
export (see [Build Your Own Data](#build-your-own-data)); the ids are the ones
the game's `midi_jingle` packet sends. The export dates from June 2026, so a
jingle added since (such as 864) has no name. It also lists the Sailing jingles
830-832 in alphabetical order rather than by id: the import stores 830 as
`advance_sailing_charting`, the jingle for charting a whole sea, and leaves 831
(a Sailing level-up) and 832 (level 99) unnamed, since nothing tells which of
them is `advance_sailing` and which `advance_sailing2`. Search them by name, id,
and table; add `--server-root` to merge in a game server's own mappings (see
[Game server data](#game-server-data)):

```sh
./osrs-wiki-cache-utils gameval-search --cache-database cache.sqlite --table npc king_dragon
./osrs-wiki-cache-utils gameval-search --cache-database cache.sqlite --table obj --id 4151
./osrs-wiki-cache-utils gameval-search --cache-database cache.sqlite --table jingle --id 53
./osrs-wiki-cache-utils gameval-search --cache-database cache.sqlite --table obj --limit 50 --offset 50 dragon
```

Exact keys rank first, then prefixes, then substrings. At most 50 matches come
back at a time; pass `--offset` (the previous page's `nextOffset`) for the
rest. `--id` matches plain integer ids only, so find `component` (`iface:com`)
and `dbcolumn` (`table:column`) rows by key. Each row lists its `sources`
(`osrs-dumps`, `mcp-osrs`, `server`); one
id can carry different names in different sources, such as `jingle_53` and
`advance_mining`. A server's `jingle` rows are not `midi_jingle` ids either:
Jagex's own jingle gamevals (cache archive 24), which servers built on them
use, number music and jingles in one list, so `advance_mining` is 935 there
but 53 in the packet. Useful tables: `varp`, `varbit`, `component` (interface
components), `interface`, `inv`, `loc`, `npc`, `obj`, `dbrow`, `dbtable`,
`dbcolumn`, `seq`, `spotanim`, `graphic` (sprites), `jingle`, `synth` (sound
effects), and `midi`.

### List a Wiki page's spawns

```sh
./osrs-wiki-cache-utils page-spawns --database wiki.sqlite \
  --cache-database cache.sqlite --title "King Black Dragon"
```

This returns every structured spawn row stored for the page (the title resolves
like `get_wiki_page`), with optional exact `--name`, `--location` substring, and
`--entity` filters (`npc`, `object` or `loc` for scenery, `item` or `obj` for
ground items). The page's Infobox Monster and Infobox NPC `id` lines are
resolved to `npc.*` gamevals; infoboxes inside a `{{Switch infobox}}` tab label
their lines with the tab. Names and locations are display text, and a row with
`area` stands for a Wiki map area (such as an infobox map's wander square) at
its centre rather than one tile.

### Read transcripts and dialogue

```sh
./osrs-wiki-cache-utils transcript --database wiki.sqlite "Making Friends with My Arm"
./osrs-wiki-cache-utils dialogue --database wiki.sqlite "Wise Old Man" --query "free stuff"
./osrs-wiki-cache-utils search-dialogue --database wiki.sqlite "free stuff"
```

`transcript` renders a `Transcript:` page (the prefix is optional, and Wiki
URLs work too) as indented text that keeps the dialogue tree: `Speaker: text`
lines, `[Option]` choices with what follows indented beneath them,
`[Condition]` branches, and flow markers such as `(End of dialogue)`. Long
transcripts page with `--offset` (the previous `nextOffset`), and `--section`
renders one section index from `sections` together with its subsections.

`dialogue` returns the same transcript as structured nodes: `id`, `parent`,
`depth`, `kind` (line, option, select, condition, action, event, box, message,
random, input, letter, text), `speaker`, and `text`, paged with
`--offset`/`--limit`. `--speaker` and `--query` filter the nodes, and each
match carries its section and enclosing option/condition path. The first page
also lists the sections (with `--section`, just that subtree), the speakers by
line count, and for NPC dialogue pages `relatedTranscripts`: other transcripts
whose participant list names the NPC, such as the quests where it speaks.

`search-dialogue` finds lines across every transcript at once: a
case-insensitive substring of at least three characters (typographic quotes
match plain ones), optionally only by `--speaker`, or every line by a speaker.
Each match gives its transcript, section index, kind, speaker, text, and the
section and option/condition path to it, exact-text matches first. It reads the
dialogue cache that `dialogue-index` builds (see
[Build Your Own Data](#build-your-own-data)), which also backs
`relatedTranscripts`.

### Quests, items, monsters, and item sources

```sh
./osrs-wiki-cache-utils quest-requirements --database wiki.sqlite "Dragon Slayer II"
./osrs-wiki-cache-utils item-info --database wiki.sqlite "Rune platebody"
./osrs-wiki-cache-utils monster-info --database wiki.sqlite "Abyssal demon" \
  --variant "Catacombs of Kourend"
./osrs-wiki-cache-utils item-sources --database wiki.sqlite "Rune platebody"
```

These follow the tools of
[osrs-wiki-mcp](https://github.com/SSanderV/osrs-wiki-mcp), but read the stored
pages' infobox templates and the tables the Wiki rendered instead of querying
the live Wiki:

- `quest-requirements`: skill levels (with boostable and required-to-start
  flags), quest points, the prerequisite-quest tree with depths, required and
  recommended items, enemies to defeat, and conditions that need judgment.
- `item-info`: every Infobox Item version with its ids, flags, value, alchemy
  prices, weight, examine text, and equipment bonuses.
- `monster-info`: every Infobox Monster variant (or one `--variant`) with
  stats, bonuses, immunities, elemental weakness, and slayer data, plus its
  spawn points and drop tables. Infoboxes inside `{{Switch infobox}}` tabs
  (such as each form of Koschei the deathless) are variants named by their tab;
  a non-combat NPC page (Infobox NPC only) says so and points to its spawns.
- `drop-sources` and `shops`: the complete Drop sources and Store locations
  list tables from an item's page, paged with `--limit`/`--offset`.
- `item-sources`: a bounded overview of an item's drops, shops, recipes, and
  ground spawns.

Titles resolve like `get_wiki_page` (redirects and case-insensitive matches),
and Wiki URLs are accepted.

### NPC interactions, dialogue, shops, drop tables, and slayer tasks by NPC id

```sh
./osrs-wiki-cache-utils npc-interactions --database wiki.sqlite 2817
./osrs-wiki-cache-utils npc-dialogue --database wiki.sqlite "Cook's Assistant"
./osrs-wiki-cache-utils shop-stock --database wiki.sqlite --npc 2817
./osrs-wiki-cache-utils npc-drops --database wiki.sqlite "Goblin"
./osrs-wiki-cache-utils slayer-tasks --database wiki.sqlite --task "abyssal demon"
```

These read a pinned [osrsreboxed-db](https://github.com/RSPSApp/osrsreboxed-db)
export (built from the Wiki and the game cache for game servers; see
[Build Your Own Data](#build-your-own-data)):

- `npc-interactions`: what an NPC id does, or every NPC with menu options under
  a name (ids that share everything are grouped): cache (gameval) names, menu
  options by 1-based op slot (the lowest is the left-click action; they come
  from the cache definitions the export was built from, so compare them with
  your server's cache), the transcript pages and variants its dialogue index
  lists, the shops it opens and through which option, and whether `npc-drops`
  and `slayer-tasks` have data for it.
- `npc-dialogue`: one conversation of a transcript page in the export's runnable
  format, compiled from the Wiki's `Transcript:` pages: the `--variant`, else
  the page's default (a heading heuristic, never a quest-state check; null when
  every conversation is post-quest or conditional), the NPC ids whose index
  entry lists it, and only the shared branches it `call`s. Steps are speech,
  choices, conditions, and actions (such as `open_shop`, whose target is a
  `shop-stock` shop name) with quest-start hooks; Wiki navigation the export
  could not resolve stays a `jump`. `transcript` and `dialogue` read the
  snapshot's own transcripts instead.
- `shop-stock`: the shops a shopkeeper opens (`--npc` id or exact name) and how
  (menu option and 1-based op slot, or `dialogue` when the shop opens from
  conversation), or a shop by `--shop` name. Each shop has its currency,
  per-mille pricing (`sellsAt`/`buysAt`/`changePer`, 1000 = 100%), owners, and
  stock with item names and restock times in ticks.
- `npc-drops`: the drop tables an NPC id rolls, or those of every NPC with a
  name (ids with the same tables are grouped): each entry's item, quantity
  range, weight out of its roll, rarity, and always, pre-roll, separate-roll,
  and nothing flags, plus tertiary rolls, brimstone-key eligibility, and every
  shared table (rare drop table, gem, herb, and seed tables) an entry rolls.
- `slayer-tasks`: a slayer master's weighted task list (`--master` id or name),
  and/or the masters assigning a `--task`, with kill ranges, extended ranges,
  level requirements, counted NPC names, and the weight total.

Checksums for every release download are in `SHA256SUMS.txt`.

## Game server data

Point `--server-root` (or `RSPS_ROOT`) at an OpenRune/RSMod-style game-server
checkout to search its own data:

- `local-cache-search` decodes the JS5 caches under `.data/cache/<NAME>`, for
  example `LIVE` and `SERVER`; `game.yml` supplies the revision.
- `local-map-search` finds where a cache's map squares place locs (scenery),
  and in a server-packed cache like `SERVER` its npc and obj spawns.
- `gameval-search` merges the server's gamevals (`.data/gamevals-binary/*.dat`,
  `.data/gamevals/*.rscm`, and content `gamevals.toml` files) with the pinned
  ones.

```sh
./osrs-wiki-cache-utils local-cache-search --server-root /path/to/server \
  --cache SERVER --type npc --id 239
./osrs-wiki-cache-utils local-cache-search --server-root /path/to/server \
  --cache LIVE --type interface --id 12
```

Types follow the pinned cache's names: `npc`, `obj` (items), `loc` (scenery),
`seq`, `enum`, `struct`, `headbar`, `hitmark`, `varbit`, `varp`, `dbrow`,
`dbtable`, `interface`, or `all`. The Kotlin `cache_search` spellings `item`,
`object`, `anim`, `healthbar`, `hitsplat`, and `widget` work too; note that
`obj` means items here, as in `config/obj`. Provide a case-insensitive query
and/or an exact `--id`. Interfaces return one row per component, all sharing the
interface id, so `--id <interface>` lists the whole widget tree in component
order. `data` is capped at 800 characters unless you filter by id. Database
columns take their gameval names.

```sh
./osrs-wiki-cache-utils local-map-search --server-root /path/to/server \
  --cache SERVER --type loc "bank booth"
./osrs-wiki-cache-utils local-map-search --server-root /path/to/server \
  --cache SERVER --type npc --x 3208 --y 3391 --radius 5
```

Map squares are decoded the way the server's or-cache does. Filter by `--id`, a
name or gameval query, and/or a tile (`--x`, `--y`, `--radius` up to 64) and
`--plane`. Each placement gives its world tile and the plane the game uses: a
loc on a bridge tile sits one plane below the one its square authors, and one
authored on plane 0 beneath a bridge is dropped, as the game drops it. Locs
carry their shape and rotation, npc spawns their respawn direction, and obj
spawns their stack size. A spawn in a square without terrain or locs is marked
`unloaded`, because or-cache's `GameMapDecoder` never loads such squares. When
several definitions match, `definitions` counts each one's placements.

The MCP server keeps decoded caches in memory and rebuilds them when the cache
files or the revision change.

## MCP

Add the server to an MCP client using absolute paths:

```json
{
  "mcpServers": {
    "osrs": {
      "command": "/absolute/path/osrs-wiki-cache-utils",
      "args": [
        "serve",
        "--database", "/absolute/path/wiki.sqlite",
        "--cache-database", "/absolute/path/cache.sqlite",
        "--code-database", "/absolute/path/runelite-code.sqlite",
        "--server-root", "/absolute/path/game-server"
      ]
    }
  }
}
```

The MCP returns source text and provenance for the client to interpret. It can
search each configured database, retrieve Wiki pages or individual sections,
retrieve exact cache records and RuneLite, Plugin Hub, or Microbot source files,
search gamevals and a Wiki page's spawns, read transcripts and structured
dialogue and search dialogue across every transcript, return quest
requirements and item, monster, drop, shop, and recipe facts, return
osrsreboxed-db NPC menu options, runnable dialogue, shops, drop tables, and
slayer tasks by NPC id, search the game
server's local caches and map placements, and search RSProx captures.
`--server-root` defaults to `RSPS_ROOT`; the RSProx tools take
`--rsprox-home`, `--rsprox-database`, and `--rsprox-jar` (see below). `reload`
re-reads server gamevals and drops decoded local caches, map placements, and
parsed captures without restarting the server.

## Live captures (`rsprox_*`)

Play the live game through RSProx and it transcribes every packet to
`<rsprox-home>/binary/<game>/<capture>.txt` (decoded, with named
varps/varbits/components). Seven CLI subcommands and six MCP tools work over
those transcripts plus a sorted transcript database — no `--database` needed:

```sh
./osrs-wiki-cache-utils rsprox-list --rsprox-database /path/to/sorted/by-activity
./osrs-wiki-cache-utils rsprox-find --rsprox-database /path/to/sorted/by-activity --fields msgs Bryophyta
./osrs-wiki-cache-utils rsprox-index --rsprox-database /path/to/sorted/by-activity --gameval-database cache.sqlite
./osrs-wiki-cache-utils rsprox-search --capture rsprox-571-rev227 --packet message_game --query Bryophyta
./osrs-wiki-cache-utils rsprox-read --capture rsprox-571-rev227 --start-line 9846 --end-line 9848
./osrs-wiki-cache-utils rsprox-ticks --capture rsprox-571-rev227 --tick 292
./osrs-wiki-cache-utils rsprox-convert --capture /path/to/capture.bin --force
```

- Home: `--rsprox-home` → `RSPROX_HOME` env var → `~/.rsprox`
- Database: `--rsprox-database` → `RSPROX_DB` env var → newest folder under
  `~/Projects` holding `fingerprints.json` (the sorted `output/` of an
  rsprox-database)
- `rsprox_find` answers *which* capture mentions an npc / obj / message /
  varbit / animation / graphic / sound by reading that database's
  `fingerprints.json` sidecar, so thousands of transcripts are filtered
  without opening any. Narrow with `fields`
  (`npcs,objs,msgs` or `seqs,spotanims,sounds`): an unfiltered name also hits
  the per-login `varps`/`varbits` dump nearly every capture carries.
  `match_case=true` separates chat text (`Bryophyta`) from lowercase gameval
  keys (`total_bryophyta_kills`)
- `rsprox-index` rebuilds the animation, graphic and sound fields (`seqs`
  from `[sequence]`, `spotanims` from `[spotanim]`, `sounds` from
  `[synth_sound]` / `[sound_area]`), resolving bare ids to gameval names via
  `--gameval-database cache.sqlite`. Keys read `name (id)` (sounds are bare
  ids — Jagex never named synths), so `rsprox-find 4847` and
  `rsprox-find aide_drawing_chalk_circle` find the same captures
- **The index is lossy both ways.** A hit is a lead, not proof; a **miss is
  not absence**. The legacy fields keep only each capture's most frequent
  keys per field, so a rare npc or item in a long session is dropped from the
  index while the transcript still contains it — but the `rsprox-index`
  fields keep every distinct key. `runclientscript` payloads
  have no field at all. Confirm either direction with `rsprox_search`
- File coverage counts only capture-named `rsprox-<n>-rev<m>.txt`; hand-named
  notes and spawn definitions are never indexed and are not reported as a
  shortfall
- Capture names that match nothing under the rsprox home resolve against that
  database, so `rsprox_search` / `rsprox_read` / `rsprox_ticks` accept a name
  straight from `rsprox_find`
- `rsprox_list` browses **the database by default** — the sorted corpus is
  what you normally want, not the handful of live recordings. It rolls up
  every category (captures, size, tick span, revisions) straight from
  `fingerprints.json`, so listing 4000+ transcripts never opens one; pass
  `category` (`bosses`, `bosses/vorkath`) to list the captures inside,
  longest session first. Every category shows by default (one line each);
  `limit` pages inside a category
- `source=live` lists captures under the rsprox home instead, with version,
  world, tick range and top packet names — use those as `packet` filters.
  `source=both` shows the database first, then the live captures. Naming a
  `category` always means the database
- `rsprox_search` needs at least one of `packet` / `query` / `tick_min` /
  `tick_max`; `query` matches packet content including nested body lines;
  `capture` accepts a name, a unique substring, or `latest` (default)
- `rsprox_ticks` reads whole `[tick]` blocks verbatim (`tick`, optional
  inclusive `end_tick`); empty ticks are noted, spans cap at 400 lines
- Size limits split by tool. `rsprox_read` and `rsprox_ticks` stream a
  bounded line window, so they work on a transcript of any size — including
  the 300 MB+ sessions a sorted database holds, and the `rsprox_list`
  database rollup is index-only so it reports them too. `rsprox_search`, and
  the live-capture half of `rsprox_list`, build a whole-file packet graph and
  refuse transcripts over 64 MB rather than exhaust memory; `rsprox_find`
  reports each capture's size
- `rsprox_convert` transcribes a `.bin` recording into its `.txt` using the
  rsprox proxy jar's `TranscribeCommand` (byte-identical to live output). Jar
  discovery: `--rsprox-jar` → `RSPROX_JAR` env var → newest
  `rsprox-proxy-*-all.jar` under `~/Projects`. Skips when the `.txt` is
  already newer than the `.bin` unless `force=true`. Custom `RSPROX_HOME`
  dirs must be named `.rsprox` — the CLI derives its config from
  `<user.home>/.rsprox`
- **`output_dir` moves, it does not copy.** The CLI always writes beside the
  `.bin` and convert then relocates the result, so an existing sibling `.txt`
  would be overwritten and carried out of its folder. Convert refuses that
  combination outright — including on `force=true`, since the skip check
  reads the *destination's* mtime and a fresh output dir has none. Downloaded
  `.bin` dumps have no sibling, so bulk conversion is unaffected; to
  re-transcribe a `.bin` that already has a transcript beside it, copy the
  `.bin` to a scratch folder and convert there

## Build Your Own Data

This requires Rust and several gigabytes of free disk space:

```sh
cargo build --release
BIN=target/release/osrs-wiki-cache-utils

$BIN snapshot --output snapshot
$BIN index --snapshot snapshot --database wiki.sqlite
```

To rebuild only the derived equipment requirement tables from an existing Wiki
index, without verifying or reading the snapshot again:

```sh
$BIN equipment-index --database wiki.sqlite
```

To add structured NPC, object, and ground-item coordinates from the stored Wiki
HTML:

```sh
$BIN spawn-index --database wiki.sqlite
$BIN spawn-search --database wiki.sqlite --entity npc --name "Citizen"
$BIN spawn-search --database wiki.sqlite --entity loc --id 15214
```

Rows come from the `LocLine`, `ObjectLocLine`, `ItemSpawnLine`, and NPC-id `Map`
templates, and, for a page with no spawn lines of that kind, from its Infobox
NPC, Monster, or Scenery `map` parameters: pins and dots become tiles, and
squares, rectangles, circles, and polygons become their centre with the area's
bounds reported as `area`. Wiki rows retain `mapId`, plane, source URL, and raw
template data; names and locations are stored as display text. A line's
`version` names its entity by the infobox's version label or switch-tab label,
a declared id, or an `idN` number. `entityId` is null when the page does not
identify which NPC or object ID is at a coordinate; the index never guesses
that mapping. Coordinates are retained exactly, including fractional Wiki
map-pin centres that are not literal game tiles.

An exact mejrs revision can also be imported for additional NPC rows:

```sh
curl -fL https://raw.githubusercontent.com/mejrs/data_osrs/6a3ca6f19d65c5609434b51cac8dee9d4af97c02/NPCList_OSRS.json -o NPCList_OSRS.json
$BIN spawn-index --database wiki.sqlite --mejrs-json NPCList_OSRS.json --mejrs-commit 6a3ca6f19d65c5609434b51cac8dee9d4af97c02
```

The source commit and file hash are recorded in `meta`. The upstream mejrs
repository does not currently declare a license, so this project makes no
license claim for imported rows. Some cache configs are genuinely unnamed, so
mejrs rows can have an empty `name`; use their numeric ID for lookup.

To build the dialogue cache behind `search-dialogue` and `relatedTranscripts`
(every `Transcript:` page parsed once, with a trigram index over line text):

```sh
$BIN dialogue-index --database wiki.sqlite
```

To import the NPC menu options, dialogue, shops, drop tables, and slayer tasks
behind `npc-interactions`, `npc-dialogue`, `shop-stock`, `npc-drops`, and
`slayer-tasks`, sparse-clone
[osrsreboxed-db](https://github.com/RSPSApp/osrsreboxed-db) and pin its commit.
Its `.gitattributes` normalizes line endings, so keep LF on checkout:

```sh
git clone -c core.autocrlf=false -c core.eol=lf --depth 1 --filter=blob:none \
  --sparse https://github.com/RSPSApp/osrsreboxed-db.git osrsreboxed-db
git -C osrsreboxed-db sparse-checkout set --no-cone /LICENSE \
  /docs/shops-by-npc.json /docs/shops-items-by-shop.json /docs/drops-json/ \
  /docs/slayer-tasks.json /docs/items-summary.json /docs/npcs-interactions.json \
  /docs/npc-dialogue-index.json /docs/npc-dialogues-minified.json \
  /docs/npcs-dialogues.LICENSE

$BIN reboxed-index --database wiki.sqlite --reboxed-dir osrsreboxed-db \
  --reboxed-commit "$(git -C osrsreboxed-db rev-parse HEAD)"
```

The checkout must be clean and at the given commit. Every export is validated
before anything is replaced, and the commit, its date, and each export's Git
blob id are recorded in `meta`. `npc-dialogues.json` and the `dialogues/`
shards hold the same records as `npc-dialogues-minified.json`, so they are not
needed.

`equipment_items.requirement_status` distinguishes parsed requirements,
explicitly requirement-free items, and unresolved Wiki prose.
`equipment_requirements` stores typed requirement atoms with their context,
evidence, and basis. Group zero atoms are all required; atoms sharing another
group number are alternatives within that required group. Atom kinds cover
skills, combat levels, quests, diaries, boss kills, mastery sets, and dynamic
quest/diary/music-track sets. Version-specific prose such as trimmed-cape
requirements is attached only to the matching item ID.
The generated item-level table is checked in at
[`data/equipment-requirements.json`](data/equipment-requirements.json).

The snapshot contains revision-pinned Parsoid HTML from current Main and
Transcript pages. Raw HTML is preserved. Explicitly historical, removed,
obsolete, and discontinued pages are excluded.

Generated Wiki and code indexes also apply the fixed content exclusions in
`src/index.rs`. These exclusions are applied to both new and incremental builds.

To build `cache.sqlite` from
[`Joshua-F/osrs-dumps`](https://github.com/Joshua-F/osrs-dumps):

```sh
GIT_LFS_SKIP_SMUDGE=1 git clone -c core.autocrlf=false --depth 1 \
  https://github.com/Joshua-F/osrs-dumps.git cache-dump

$BIN cache-index \
  --cache-dump cache-dump \
  --cache-commit "$(git -C cache-dump rev-parse HEAD)" \
  --database cache.sqlite
```

Besides the searchable records, `cache-index` refreshes a `gamevals` table from
`symbols/**/*.sym`; older cache databases gain it on their next run. Line
endings are normalized when the dump is read, so a CRLF checkout or a CRLF
revision does not change record content.

Rerun these commands to update the data. Unchanged records are reused, and
interrupted builds resume automatically.

To name jingles, sparse-clone mcp-osrs, pin its commit, and import its
`soundtypes.txt` into the cache database. A fresh `cache-index` build (a new or
incompatible database) starts without these names, so rerun this afterwards:

```sh
git clone -c core.autocrlf=false --depth 1 --filter=blob:none --sparse \
  https://github.com/JayArrowz/mcp-osrs.git mcp-osrs
git -C mcp-osrs sparse-checkout set --no-cone /LICENSE /data/soundtypes.txt

$BIN gameval-index --database cache.sqlite --mcp-osrs-dir mcp-osrs \
  --mcp-osrs-commit "$(git -C mcp-osrs rev-parse HEAD)"
```

To build `runelite-code.sqlite`, clone the Plugin Hub source aggregate and
sparse RuneLite, Plugin Hub tooling, HTTP API, and Microbot checkouts, then pin
every exact commit:

```sh
git clone --depth 1 \
  https://github.com/JZomDev/pluginhub-searcher.git pluginhub-searcher
git clone --depth 1 --filter=blob:none --sparse \
  https://github.com/runelite/runelite.git runelite
git -C runelite sparse-checkout set runelite-api runelite-client
git clone --depth 1 \
  https://github.com/runelite/plugin-hub-tooling.git plugin-hub-tooling
git clone --depth 1 --filter=blob:none --sparse \
  https://github.com/runelite/api.runelite.net.git api.runelite.net
git -C api.runelite.net sparse-checkout set http-api
git clone --depth 1 --filter=blob:none --sparse \
  https://github.com/chsami/Microbot.git microbot
git -C microbot sparse-checkout set \
  runelite-client/src/main/java/net/runelite/client/plugins/microbot \
  runelite-client/src/test/java/net/runelite/client/plugins/microbot
git clone --depth 1 https://github.com/chsami/Microbot-Hub.git microbot-hub

$BIN code-index \
  --database runelite-code.sqlite \
  --pluginhub-repo pluginhub-searcher \
  --pluginhub-commit "$(git -C pluginhub-searcher rev-parse HEAD)" \
  --runelite-repo runelite \
  --runelite-commit "$(git -C runelite rev-parse HEAD)" \
  --tooling-repo plugin-hub-tooling \
  --tooling-commit "$(git -C plugin-hub-tooling rev-parse HEAD)" \
  --http-api-repo api.runelite.net \
  --http-api-commit "$(git -C api.runelite.net rev-parse HEAD)" \
  --microbot-repo microbot \
  --microbot-commit "$(git -C microbot rev-parse HEAD)" \
  --microbot-hub-repo microbot-hub \
  --microbot-hub-commit "$(git -C microbot-hub rev-parse HEAD)"

$BIN verify --code-database runelite-code.sqlite
```

At the pinned revisions this indexes 47,777 Java files: 43,222 from the 2,559
plugin records bundled by `pluginhub-searcher` (including unavailable and
build-failing records), Java from `runelite-api`, `runelite-client`, Plugin Hub
tooling, and the RuneLite HTTP API module, and 2,834 Microbot client and
Microbot Hub files. Original Plugin Hub repositories are not cloned or fetched
individually. The database retains each file's source repository, pinned
commit, immutable URL, and source header; upstream sources retain their
individual licenses.

The Microbot client contributes only the `net.runelite.client.plugins.microbot`
package tree, in both main and test sources; the rest of that fork duplicates
upstream RuneLite, which is already indexed. The Microbot Hub is a single
monorepo whose plugin sources are indexed directly from its git tree. Microbot
kinds are `microbot-client` (client main sources), `microbot-client-test`
(client tests), `microbothub` (the Hub's loose shared main-source files),
`microbothub-test` (Hub tests), and `microbothub/<pluginPackage>` (one of the
164 Hub plugin packages).

## License

Wiki content is [CC BY-NC-SA 3.0](https://creativecommons.org/licenses/by-nc-sa/3.0/)
with per-revision attribution. Game-cache data has separate provenance. The
osrsreboxed-db shops, drop tables, slayer tasks, and dialogue are Wiki-derived
data under the same license, credited to its contributors at the pinned commit;
none of that project's GPL-3.0 code is used. Game dialogue is copyright Jagex,
the Wiki's [additional terms](https://meta.weirdgloop.org/w/Licensing) apply,
and a database built with its dialogue should be shared with
`docs/npcs-dialogues.LICENSE`. The NPC menu options are game-cache data from
the cache's NPC definitions, with no license declared. Jingle names come from
mcp-osrs's `data/soundtypes.txt` (MIT, copyright 2025 JayArrowz) at the pinned
commit. The
RuneLite and Plugin Hub sources retain their individual upstream licenses.
Microbot client and Microbot Hub sources are BSD-2-Clause and retain their
upstream copyright headers. The source code in this repository is MIT licensed.
