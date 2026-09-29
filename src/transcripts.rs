//! `Transcript:` pages read from stored Parsoid HTML: nesting-preserving text for reading
//! a whole transcript, and structured dialogue nodes (speaker lines, options, conditions,
//! flow markers) for searching or implementing dialogue. Structure comes from the Wiki's
//! transcript templates (`topt`, `tcond`, `tact`, `tselect`, `tbox`, `qact`, …).

use anyhow::{Context, Result, bail};
use parsoid::{Wikicode, node::Wikinode, prelude::*};
use rusqlite::{Connection, Transaction, params};
use schemars::JsonSchema;
use serde::Serialize;

use crate::extract::{compact_space, direct_rows};
use crate::index::Provenance;
use crate::wikitext::{
    self, WikiPage, attribute, has_class, heading_level, is_tag, node_text, nodes_text,
};

/// Title prefix of transcript pages.
pub(crate) const PREFIX: &str = "Transcript:";
/// Wiki namespace number of `Transcript:` pages.
const NAMESPACE: i64 = 120;
const TEXT_CAP: usize = 30_000;
pub(crate) const DEFAULT_NODE_LIMIT: usize = 200;
const MAX_NODE_LIMIT: usize = 1_000;
const SPEAKER_CAP: usize = 50;
const SPEAKER_NAME_CAP: usize = 60;

/// What one transcript node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DialogueKind {
    /// A spoken line; `speaker` names who says it.
    Line,
    /// A dialogue option the player can pick; its children are what follows.
    Option,
    /// An option-menu prompt such as "Select an Option".
    Select,
    /// A branch condition; its children apply when it holds.
    Condition,
    /// A flow marker such as "(End of dialogue)" or "(Same as below)".
    Action,
    /// A narrated game event, such as a quest cutscene step.
    Event,
    /// Chatbox text that is not speech, such as an item or instruction box.
    Box,
    /// A game message in the chatbox.
    Message,
    /// A random-dialogue selector; its children are the alternatives.
    Random,
    /// A player text-input prompt.
    Input,
    /// Letter, book, or journal text.
    Letter,
    /// Anything else: narration, notes, table rows.
    Text,
}

impl DialogueKind {
    const ALL: [Self; 12] = [
        Self::Line,
        Self::Option,
        Self::Select,
        Self::Condition,
        Self::Action,
        Self::Event,
        Self::Box,
        Self::Message,
        Self::Random,
        Self::Input,
        Self::Letter,
        Self::Text,
    ];

    /// The kind whose `label` this is, as stored in the dialogue cache.
    fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.label() == label)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Line => "Line",
            Self::Option => "Option",
            Self::Select => "Select",
            Self::Condition => "Condition",
            Self::Action => "Action",
            Self::Event => "Event",
            Self::Box => "Box",
            Self::Message => "Message",
            Self::Random => "Random",
            Self::Input => "Input",
            Self::Letter => "Letter",
            Self::Text => "Text",
        }
    }
}

/// One transcript node in document order; `parent` and `depth` give the dialogue tree.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DialogueNode {
    /// Position in the whole transcript, stable across calls.
    pub id: usize,
    /// `id` of the enclosing option, condition, or line; absent at a section's top level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    /// Nesting depth below the section's top level.
    pub depth: usize,
    /// Index of the section holding the node (see `sections`).
    pub section: usize,
    pub kind: DialogueKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    pub text: String,
    /// The line is overhead chat rather than a dialogue box.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub overhead: bool,
    /// Section headings, then enclosing options/conditions/lines, outermost first;
    /// filled for `speaker`/`query` matches only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<String>,
}

/// One transcript section; `index` is what the `section` parameter takes.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptSection {
    pub index: usize,
    pub heading: String,
    pub level: usize,
    /// Index of the enclosing section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    /// Dialogue nodes in this section and its subsections.
    pub nodes: usize,
}

/// How many lines one speaker has in the selected sections.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpeakerCount {
    pub speaker: String,
    pub lines: usize,
}

/// A transcript rendered as indented text, paged by character offset.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptOutput {
    pub title: String,
    pub url: String,
    /// The `{{Transcript}}` type, such as `quest`, `npc`, `item`, or `event`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_type: Option<String>,
    /// Participants named by the page's `{{Transcript list}}`. This and the other page
    /// metadata (`notices`, `sections`) come on the first page (offset 0) only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub involves: Vec<String>,
    /// Editorial notices such as incomplete-transcript reasons.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    /// The page's sections, or with `section` that section and its subsections.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<TranscriptSection>,
    /// The section rendered (with its subsections); absent for the whole page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<usize>,
    /// Two spaces of indent per nesting level. Lines read `Speaker: text`; other nodes
    /// carry a `[Option]`, `[Condition]`, `[Select]`, `[Event]`, `[Box]`, `[Message]`,
    /// `[Random]`, `[Input]`, or `[Letter]` tag; flow markers read like
    /// `(End of dialogue)`; overhead chat ends with `[overhead]`.
    pub content: String,
    pub total_characters: usize,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub truncated: bool,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// Structured dialogue nodes of a transcript, optionally filtered and paged.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DialogueOutput {
    pub title: String,
    pub url: String,
    /// The `{{Transcript}}` type, such as `npc`, `quest`, `item`, or `event`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_type: Option<String>,
    /// Participants named by the page's `{{Transcript list}}`. This and the other page
    /// metadata (`notices`, `sections`, `speakers`, `relatedTranscripts`) come on the
    /// first page (offset 0) only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub involves: Vec<String>,
    /// Editorial notices such as incomplete-transcript reasons.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    /// The page's sections, or with `section` that section and its subsections.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<TranscriptSection>,
    /// Speakers in the selected sections by line count, before `speaker`/`query` filters.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<SpeakerCount>,
    pub nodes: Vec<DialogueNode>,
    /// Nodes matching the section and filters.
    pub total: usize,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// Other transcripts whose participant list names this NPC, such as the quest
    /// transcripts holding its quest dialogue (NPC dialogue pages only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_transcripts: Vec<String>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// Selection, filters, and paging for `dialogue`.
pub(crate) struct DialogueQuery<'a> {
    pub section: Option<usize>,
    pub speaker: Option<&'a str>,
    pub query: Option<&'a str>,
    pub offset: usize,
    pub limit: usize,
}

/// Renders a transcript page (or one section with its subsections) as indented text.
pub(crate) fn transcript(
    page: WikiPage,
    html: &str,
    section: Option<usize>,
    offset: usize,
) -> Result<TranscriptOutput> {
    let parsed = parse(html)?;
    let selected = selection(&parsed, section)?;
    let text = render(&parsed, &selected);
    let total_characters = text.chars().count();
    if offset > total_characters {
        bail!("offset {offset} is past the end of the transcript ({total_characters} characters)");
    }
    let (content, next_offset) = window(&text, offset, TEXT_CAP);
    let mut warnings = Vec::new();
    if let Some(next) = next_offset {
        warnings.push(format!(
            "Content truncated at {TEXT_CAP} characters; call again with offset={next} to continue."
        ));
    }
    if parsed.nodes.is_empty() {
        warnings.push("No transcript lines were found on this page.".to_string());
    }
    let first_page = offset == 0;
    Ok(TranscriptOutput {
        title: page.title,
        url: page.url,
        sections: if first_page {
            summaries(&parsed, &selected)
        } else {
            Vec::new()
        },
        transcript_type: parsed.transcript_type,
        involves: if first_page {
            parsed.involves
        } else {
            Vec::new()
        },
        notices: if first_page {
            parsed.notices
        } else {
            Vec::new()
        },
        section,
        content: content.to_string(),
        total_characters,
        offset,
        next_offset,
        truncated: next_offset.is_some(),
        warnings,
        provenance: page.provenance,
    })
}

/// Structured dialogue nodes of a transcript page, filtered by section, speaker, and
/// text, paged by node offset. `related_transcripts` is left for the caller to fill.
pub(crate) fn dialogue(
    page: WikiPage,
    html: &str,
    request: &DialogueQuery<'_>,
) -> Result<DialogueOutput> {
    let parsed = parse(html)?;
    let selected = selection(&parsed, request.section)?;
    let in_selection = |node: &&DialogueNode| selected.binary_search(&node.section).is_ok();
    let first_page = request.offset == 0;
    let speakers = if first_page {
        speaker_counts(parsed.nodes.iter().filter(in_selection))
    } else {
        Vec::new()
    };
    let speaker = request
        .speaker
        .map(str::trim)
        .filter(|speaker| !speaker.is_empty())
        .map(str::to_lowercase);
    let query = request
        .query
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_lowercase);
    let filtered = speaker.is_some() || query.is_some();
    let matches = parsed
        .nodes
        .iter()
        .filter(in_selection)
        .filter(|node| {
            speaker.as_ref().is_none_or(|speaker| {
                node.speaker
                    .as_ref()
                    .is_some_and(|name| name.to_lowercase() == *speaker)
            })
        })
        .filter(|node| {
            query
                .as_ref()
                .is_none_or(|query| node.text.to_lowercase().contains(query))
        })
        .collect::<Vec<_>>();
    let limit = request.limit.clamp(1, MAX_NODE_LIMIT);
    let total = matches.len();
    let nodes = matches
        .iter()
        .skip(request.offset)
        .take(limit)
        .map(|node| {
            let mut node = (*node).clone();
            if filtered {
                node.context = context(&parsed, &node);
            }
            node
        })
        .collect::<Vec<_>>();
    let end = request.offset + nodes.len();
    let next_offset = (end < total).then_some(end);
    let mut warnings = Vec::new();
    if let Some(next) = next_offset {
        warnings.push(format!(
            "Returned {} of {total} nodes; call again with offset={next} to continue.",
            nodes.len()
        ));
    }
    if total == 0 {
        warnings.push(if filtered {
            "No nodes matched the speaker/query filters; see `speakers` for the names used."
                .to_string()
        } else {
            "No transcript lines were found in the selected sections.".to_string()
        });
    }
    Ok(DialogueOutput {
        title: page.title,
        url: page.url,
        sections: if first_page {
            summaries(&parsed, &selected)
        } else {
            Vec::new()
        },
        transcript_type: parsed.transcript_type,
        involves: if first_page {
            parsed.involves
        } else {
            Vec::new()
        },
        notices: if first_page {
            parsed.notices
        } else {
            Vec::new()
        },
        speakers,
        nodes,
        total,
        offset: request.offset,
        next_offset,
        related_transcripts: Vec::new(),
        warnings,
        provenance: page.provenance,
    })
}

/// Whether a transcript type is NPC dialogue, whose NPC may speak in other transcripts.
pub(crate) fn is_npc_dialogue(transcript_type: Option<&str>) -> bool {
    matches!(transcript_type, None | Some("npc"))
}

/// Titles of other transcripts whose `{{Transcript list}}` names `subject`, in title
/// order, from the dialogue cache; `None` when the cache has not been built.
pub(crate) fn related_transcripts(
    connection: &Connection,
    subject: &str,
    own_page: i64,
) -> Result<Option<Vec<String>>> {
    if !cache_built(connection)? {
        return Ok(None);
    }
    let mut statement = connection.prepare(
        "SELECT p.title FROM dialogue_participants d JOIN pages p ON p.id = d.page_id
         WHERE d.name = ?1 COLLATE NOCASE AND d.page_id <> ?2
         ORDER BY p.title",
    )?;
    let titles = statement
        .query_map(params![subject, own_page], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(Some(titles))
}

/// Whether `dialogue-index` has built the dialogue cache in this database.
pub(crate) fn cache_built(connection: &Connection) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'dialogues')",
        [],
        |row| row.get(0),
    )?)
}

/// Adds the dialogue cache tables to an existing Wiki index.
pub(crate) fn create_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS dialogue_pages(
           page_id INTEGER PRIMARY KEY REFERENCES pages(id) ON DELETE CASCADE,
           transcript_type TEXT
         );
         CREATE TABLE IF NOT EXISTS dialogue_participants(
           page_id INTEGER NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
           name TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS dialogue_participants_name
           ON dialogue_participants(name COLLATE NOCASE);
         CREATE TABLE IF NOT EXISTS dialogue_sections(
           page_id INTEGER NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
           section INTEGER NOT NULL,
           heading TEXT,
           parent INTEGER,
           PRIMARY KEY(page_id, section)
         );
         CREATE TABLE IF NOT EXISTS dialogue_nodes(
           row_id INTEGER PRIMARY KEY,
           page_id INTEGER NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
           node INTEGER NOT NULL,
           parent INTEGER,
           section INTEGER NOT NULL,
           kind TEXT NOT NULL,
           speaker TEXT,
           text TEXT NOT NULL,
           overhead INTEGER NOT NULL,
           UNIQUE(page_id, node)
         );
         CREATE INDEX IF NOT EXISTS dialogue_nodes_speaker
           ON dialogue_nodes(speaker COLLATE NOCASE);
         CREATE VIRTUAL TABLE IF NOT EXISTS dialogue_search
           USING fts5(text, content = '', tokenize = 'trigram');",
    )?;
    Ok(())
}

/// Replaces the dialogue cache with every stored `Transcript:` page, parsed: one row per
/// dialogue node with its sections and participants, plus a trigram index over node text.
/// Returns the transcript and node counts.
pub(crate) fn rebuild(transaction: &Transaction<'_>) -> Result<(usize, usize)> {
    transaction.execute_batch(
        "DELETE FROM dialogue_nodes;
         DELETE FROM dialogue_sections;
         DELETE FROM dialogue_participants;
         DELETE FROM dialogue_pages;
         INSERT INTO dialogue_search(dialogue_search) VALUES ('delete-all');",
    )?;
    let mut pages = transaction.prepare(
        "SELECT id, title, raw_content_zstd FROM pages
         WHERE source_kind = 'wiki' AND namespace = ?1 ORDER BY id",
    )?;
    let mut insert_page = transaction
        .prepare("INSERT INTO dialogue_pages(page_id, transcript_type) VALUES (?1, ?2)")?;
    let mut insert_participant =
        transaction.prepare("INSERT INTO dialogue_participants(page_id, name) VALUES (?1, ?2)")?;
    let mut insert_section = transaction.prepare(
        "INSERT INTO dialogue_sections(page_id, section, heading, parent) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut insert_node = transaction.prepare(
        "INSERT INTO dialogue_nodes(page_id, node, parent, section, kind, speaker, text, overhead)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    let mut insert_search =
        transaction.prepare("INSERT INTO dialogue_search(rowid, text) VALUES (?1, ?2)")?;
    let (mut page_count, mut node_count) = (0, 0);
    let mut rows = pages.query([NAMESPACE])?;
    while let Some(row) = rows.next()? {
        let page_id: i64 = row.get(0)?;
        let title: String = row.get(1)?;
        let html = zstd::stream::decode_all(row.get_ref(2)?.as_blob()?)
            .with_context(|| format!("decode stored HTML for {title}"))?;
        let html = String::from_utf8(html).with_context(|| format!("decode UTF-8 for {title}"))?;
        let parsed = parse(&html).with_context(|| format!("parse {title}"))?;
        insert_page.execute(params![page_id, parsed.transcript_type])?;
        for name in &parsed.involves {
            insert_participant.execute(params![page_id, name])?;
        }
        for (index, section) in parsed.sections.iter().enumerate() {
            insert_section.execute(params![
                page_id,
                index as i64,
                section.heading,
                section.parent.map(|parent| parent as i64)
            ])?;
        }
        for node in &parsed.nodes {
            insert_node.execute(params![
                page_id,
                node.id as i64,
                node.parent.map(|parent| parent as i64),
                node.section as i64,
                node.kind.label(),
                node.speaker,
                node.text,
                node.overhead,
            ])?;
            insert_search.execute(params![
                transaction.last_insert_rowid(),
                fold_quotes(&node.text)
            ])?;
        }
        page_count += 1;
        node_count += parsed.nodes.len();
    }
    transaction.execute(
        "INSERT INTO meta(key, value) VALUES ('dialogues', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [serde_json::json!({
            "indexedAt": chrono::Utc::now().to_rfc3339(),
            "pages": page_count,
            "nodes": node_count,
            "source": "stored Wiki snapshot"
        })
        .to_string()],
    )?;
    Ok((page_count, node_count))
}

/// Text as `search_dialogue` matches it: typographic quotes folded to ASCII, so a query
/// typed with `'` finds a line the Wiki wrote with `’`.
fn fold_quotes(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            '‘' | '’' => '\'',
            '“' | '”' => '"',
            other => other,
        })
        .collect()
}

pub(crate) const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 100;
const MIN_QUERY_CHARACTERS: usize = 3;

/// Filters and paging for `search_dialogue`.
pub(crate) struct DialogueSearch<'a> {
    pub query: Option<&'a str>,
    pub speaker: Option<&'a str>,
    pub offset: usize,
    pub limit: usize,
}

/// One cached dialogue node that matched `search_dialogue`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DialogueMatch {
    pub title: String,
    /// Section index: pass it to get_wiki_transcript or get_wiki_dialogue for the branch.
    pub section: usize,
    pub kind: DialogueKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub overhead: bool,
    /// Section headings, then enclosing options, conditions, and lines, outermost first.
    pub context: Vec<String>,
}

/// Dialogue found across every cached transcript.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DialogueSearchOutput {
    pub results: Vec<DialogueMatch>,
    pub total: usize,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// Cached dialogue nodes whose text contains `query` and/or whose speaker is `speaker`:
/// exact-text matches first, then by transcript title and document order. Returns each
/// match with its page id, plus the uncapped match count.
pub(crate) fn search(
    connection: &Connection,
    request: &DialogueSearch<'_>,
) -> Result<(Vec<(i64, DialogueMatch)>, usize)> {
    if !cache_built(connection)? {
        bail!(
            "this database has no dialogue cache; run `dialogue-index --database <wiki.sqlite>` to build it"
        );
    }
    let query = request
        .query
        .map(|query| fold_quotes(&compact_space(query)))
        .filter(|query| !query.is_empty());
    let speaker = request
        .speaker
        .map(str::trim)
        .filter(|speaker| !speaker.is_empty());
    match &query {
        None if speaker.is_none() => bail!("provide query and/or speaker"),
        Some(query) if query.chars().count() < MIN_QUERY_CHARACTERS => {
            bail!("query must be at least {MIN_QUERY_CHARACTERS} characters")
        }
        _ => {}
    }
    let phrase = query
        .as_ref()
        .map(|query| format!("\"{}\"", query.replace('"', "\"\"")));
    let (from, filter) = if phrase.is_some() {
        (
            "dialogue_search s JOIN dialogue_nodes n ON n.row_id = s.rowid",
            "dialogue_search MATCH ?1 AND (?2 IS NULL OR n.speaker = ?2 COLLATE NOCASE)",
        )
    } else {
        (
            "dialogue_nodes n",
            "?1 IS NULL AND n.speaker = ?2 COLLATE NOCASE",
        )
    };
    let total: i64 = connection.query_row(
        &format!("SELECT count(*) FROM {from} WHERE {filter}"),
        params![phrase, speaker],
        |row| row.get(0),
    )?;
    let limit = request.limit.clamp(1, MAX_SEARCH_LIMIT);
    let rows = connection
        .prepare(&format!(
            "SELECT n.page_id, p.title, n.parent, n.section, n.kind, n.speaker, n.text, n.overhead
             FROM {from} JOIN pages p ON p.id = n.page_id
             WHERE {filter}
             ORDER BY lower(n.text) = lower(?3) DESC, p.title, n.node
             LIMIT ?4 OFFSET ?5"
        ))?
        .query_map(
            params![phrase, speaker, query, limit as i64, request.offset as i64],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut matches = Vec::with_capacity(rows.len());
    for (page_id, title, parent, section, kind, speaker, text, overhead) in rows {
        matches.push((
            page_id,
            DialogueMatch {
                context: cached_context(connection, page_id, section, parent)?,
                title,
                section: usize::try_from(section).context("negative section index")?,
                kind: stored_kind(&kind)?,
                speaker,
                text,
                overhead,
            },
        ));
    }
    Ok((matches, usize::try_from(total).unwrap_or(0)))
}

fn stored_kind(label: &str) -> Result<DialogueKind> {
    DialogueKind::from_label(label).with_context(|| {
        format!("dialogue cache holds unknown node kind {label}; rerun dialogue-index")
    })
}

/// `context` for a cached node: its section headings, then the labels of the nodes
/// enclosing it, outermost first.
fn cached_context(
    connection: &Connection,
    page_id: i64,
    section: i64,
    mut parent: Option<i64>,
) -> Result<Vec<String>> {
    let mut sections = connection.prepare_cached(
        "SELECT heading, parent FROM dialogue_sections WHERE page_id = ?1 AND section = ?2",
    )?;
    let mut path = Vec::new();
    let mut next = Some(section);
    while let Some(index) = next {
        let (heading, up): (Option<String>, Option<i64>) = sections
            .query_row(params![page_id, index], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        path.extend(heading);
        next = up;
    }
    path.reverse();
    let mut nodes = connection.prepare_cached(
        "SELECT parent, kind, speaker, text, overhead FROM dialogue_nodes
         WHERE page_id = ?1 AND node = ?2",
    )?;
    let mut ancestors = Vec::new();
    while let Some(id) = parent {
        let (up, kind, speaker, text, overhead): (
            Option<i64>,
            String,
            Option<String>,
            String,
            bool,
        ) = nodes.query_row(params![page_id, id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        ancestors.push(label(
            stored_kind(&kind)?,
            speaker.as_deref(),
            &text,
            overhead,
        ));
        parent = up;
    }
    path.extend(ancestors.into_iter().rev());
    Ok(path)
}

struct Parsed {
    transcript_type: Option<String>,
    involves: Vec<String>,
    notices: Vec<String>,
    sections: Vec<SectionRange>,
    nodes: Vec<DialogueNode>,
}

/// A section and the node range `[start, end)` covering it and its subsections.
struct SectionRange {
    heading: Option<String>,
    level: usize,
    parent: Option<usize>,
    start: usize,
    end: usize,
}

fn parse(html: &str) -> Result<Parsed> {
    let code = Wikicode::new(html);
    let mut transcript_type = None;
    let mut involves: Vec<String> = Vec::new();
    let mut notices = Vec::new();
    for template in wikitext::page_templates(&code)? {
        let first = || {
            template
                .positional()
                .first()
                .map(|value| wikitext::clean(value))
                .filter(|value| !value.is_empty())
        };
        match template.name.as_str() {
            "transcript" => transcript_type = first().map(|kind| kind.to_lowercase()),
            "transcript list" => {
                for name in template.positional() {
                    let name = wikitext::clean(name);
                    if !name.is_empty() && !involves.contains(&name) {
                        involves.push(name);
                    }
                }
            }
            "incomplete" => notices.push(match first() {
                Some(reason) => format!("Incomplete: {reason}"),
                None => "Incomplete transcript".to_string(),
            }),
            _ => {}
        }
    }

    let mut parser = Parser::default();
    let body = code
        .select_first("body")
        .context("stored transcript HTML has no body")?;
    let sections = body
        .children()
        .filter(|child| is_tag(child, "section"))
        .collect::<Vec<_>>();
    if sections.is_empty() {
        parser.section(&body, None);
    } else {
        for section in &sections {
            parser.section(section, None);
        }
    }
    Ok(Parsed {
        transcript_type,
        involves,
        notices,
        sections: parser.sections,
        nodes: parser.nodes,
    })
}

/// Where a node goes: its section, nesting depth, and parent node.
#[derive(Clone, Copy)]
struct Place {
    section: usize,
    depth: usize,
    parent: Option<usize>,
}

#[derive(Default)]
struct Parser {
    sections: Vec<SectionRange>,
    nodes: Vec<DialogueNode>,
}

impl Parser {
    fn section(&mut self, section: &Wikinode, parent: Option<usize>) {
        let index = self.sections.len();
        let heading = section
            .children()
            .find(|child| heading_level(child).is_some());
        self.sections.push(SectionRange {
            heading: heading
                .as_ref()
                .map(node_text)
                .filter(|text| !text.is_empty()),
            level: heading.as_ref().and_then(heading_level).unwrap_or(1),
            parent,
            start: self.nodes.len(),
            end: self.nodes.len(),
        });
        let place = Place {
            section: index,
            depth: 0,
            parent: None,
        };
        for child in section.children() {
            if is_tag(&child, "section") {
                self.section(&child, Some(index));
            } else {
                self.block(&child, place);
            }
        }
        self.sections[index].end = self.nodes.len();
    }

    fn block(&mut self, node: &Wikinode, place: Place) {
        if let Some(text) = node.as_text() {
            let text = compact_space(&text.borrow());
            if !text.is_empty() {
                self.push(place, DialogueKind::Text, None, text, false);
            }
            return;
        }
        let Some(element) = node.as_element() else {
            return;
        };
        match element.name.local.as_ref() {
            "ul" | "ol" | "dl" => {
                for item in node.children().filter(|child| {
                    is_tag(child, "li") || is_tag(child, "dd") || is_tag(child, "dt")
                }) {
                    self.item(&item, place);
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "style" | "script" | "link" | "meta"
            | "figure" | "img" | "noscript" | "br" | "hr" => {}
            "table" => self.table(node, place),
            "div" | "center" | "blockquote" if !is_content_box(node) => {
                if has_class(node, "seealso") || has_class(node, "navbox") {
                    return;
                }
                for child in node.children() {
                    self.block(&child, place);
                }
            }
            _ => {
                self.content(std::slice::from_ref(node), place);
            }
        }
    }

    fn table(&mut self, table: &Wikinode, place: Place) {
        if ["messagebox", "navbox", "infobox"]
            .iter()
            .any(|class| has_class(table, class))
        {
            return;
        }
        for row in direct_rows(table) {
            let text = row
                .children()
                .filter(|cell| is_tag(cell, "th") || is_tag(cell, "td"))
                .map(|cell| node_text(&cell))
                .filter(|cell| !cell.is_empty())
                .collect::<Vec<_>>()
                .join(" | ");
            if !text.is_empty() {
                self.push(place, DialogueKind::Text, None, text, false);
            }
        }
    }

    /// A list item: its own content becomes one node; nested lists become its children.
    fn item(&mut self, item: &Wikinode, place: Place) {
        let (lists, own): (Vec<_>, Vec<_>) = item
            .children()
            .partition(|child| is_tag(child, "ul") || is_tag(child, "ol") || is_tag(child, "dl"));
        let children = match self.content(&own, place) {
            Some(id) => Place {
                depth: place.depth + 1,
                parent: Some(id),
                ..place
            },
            None => place,
        };
        for list in &lists {
            self.block(list, children);
        }
    }

    /// Classifies inline content (one list item's own nodes) and records it.
    fn content(&mut self, nodes: &[Wikinode], place: Place) -> Option<usize> {
        if let Some(option) = descendants(nodes).find(|node| has_class(node, "transcript-opt")) {
            let text = node_text(&option);
            return self.push(place, DialogueKind::Option, None, text, false);
        }
        let templates = transcluded(nodes);
        let overhead = templates.iter().any(|name| name == "overhead");
        if let Some((speaker, text)) = speaker_line(nodes) {
            return self.push(place, DialogueKind::Line, Some(speaker), text, overhead);
        }
        let kind = templates
            .iter()
            .find_map(|name| template_kind(name))
            .or_else(|| {
                descendants(nodes).find_map(|node| {
                    if has_class(&node, "transcript-chatbox") {
                        Some(DialogueKind::Box)
                    } else if has_class(&node, "quest-action") {
                        Some(DialogueKind::Event)
                    } else if has_class(&node, "godletter") {
                        Some(DialogueKind::Letter)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(if overhead {
                DialogueKind::Line
            } else {
                DialogueKind::Text
            });
        self.push(place, kind, None, nodes_text(nodes), overhead)
    }

    fn push(
        &mut self,
        place: Place,
        kind: DialogueKind,
        speaker: Option<String>,
        text: String,
        overhead: bool,
    ) -> Option<usize> {
        if text.is_empty() && speaker.is_none() {
            return None;
        }
        let id = self.nodes.len();
        self.nodes.push(DialogueNode {
            id,
            parent: place.parent,
            depth: place.depth,
            section: place.section,
            kind,
            speaker,
            text,
            overhead,
            context: Vec::new(),
        });
        Some(id)
    }
}

fn descendants(nodes: &[Wikinode]) -> impl Iterator<Item = Wikinode> + '_ {
    nodes.iter().flat_map(|node| node.inclusive_descendants())
}

/// Names of the templates transcluded inside `nodes`, in document order.
fn transcluded(nodes: &[Wikinode]) -> Vec<String> {
    descendants(nodes)
        .filter(|node| {
            attribute(node, "typeof").is_some_and(|types| {
                types
                    .split_ascii_whitespace()
                    .any(|kind| kind == "mw:Transclusion")
            })
        })
        .flat_map(|node| wikitext::node_templates(&node))
        .map(|template| template.name)
        .collect()
}

/// `<b>Name:</b> text` (or `<b>Name</b>: text`) as `(speaker, text)`.
fn speaker_line(nodes: &[Wikinode]) -> Option<(String, String)> {
    let start = nodes.iter().position(|node| {
        node.as_element().is_some()
            || node
                .as_text()
                .is_some_and(|text| !text.borrow().trim().is_empty())
    })?;
    let bold = &nodes[start];
    if !is_tag(bold, "b") {
        return None;
    }
    let label = node_text(bold);
    let rest = nodes_text(&nodes[start + 1..]);
    let (speaker, text) = match label.strip_suffix(':') {
        Some(speaker) => (speaker.trim_end().to_string(), rest),
        None => {
            let text = rest.strip_prefix(':')?.trim_start().to_string();
            (label, text)
        }
    };
    (!speaker.is_empty() && speaker.chars().count() <= SPEAKER_NAME_CAP).then_some((speaker, text))
}

fn template_kind(name: &str) -> Option<DialogueKind> {
    Some(match name {
        "topt" => DialogueKind::Option,
        "tselect" => DialogueKind::Select,
        "tcond" => DialogueKind::Condition,
        "tact" => DialogueKind::Action,
        "qact" => DialogueKind::Event,
        "tbox" => DialogueKind::Box,
        "mes" => DialogueKind::Message,
        "trandom" => DialogueKind::Random,
        "tinput" => DialogueKind::Input,
        "letter" | "god letter" => DialogueKind::Letter,
        _ => return None,
    })
}

/// A div rendered by a transcript template, read as one node rather than a wrapper.
fn is_content_box(node: &Wikinode) -> bool {
    [
        "transcript-opt",
        "transcript-chatbox",
        "quest-action",
        "godletter",
    ]
    .iter()
    .any(|class| has_class(node, class))
        || wikitext::node_templates(node)
            .iter()
            .any(|template| template_kind(&template.name).is_some())
}

/// The section and every subsection under it, in document order.
fn selection(parsed: &Parsed, section: Option<usize>) -> Result<Vec<usize>> {
    let count = parsed.sections.len();
    let Some(root) = section else {
        return Ok((0..count).collect());
    };
    if root >= count {
        bail!(
            "section {root} does not exist; this transcript has sections 0-{}",
            count.saturating_sub(1)
        );
    }
    Ok((root..count)
        .take_while(|&index| index == root || within(parsed, index, root))
        .collect())
}

fn within(parsed: &Parsed, mut index: usize, root: usize) -> bool {
    while let Some(parent) = parsed.sections[index].parent {
        if parent == root {
            return true;
        }
        index = parent;
    }
    false
}

/// Summaries of the `selected` sections (ascending indices).
fn summaries(parsed: &Parsed, selected: &[usize]) -> Vec<TranscriptSection> {
    selected
        .iter()
        .map(|&index| {
            let section = &parsed.sections[index];
            TranscriptSection {
                index,
                heading: section
                    .heading
                    .clone()
                    .unwrap_or_else(|| "Lead".to_string()),
                level: section.level,
                parent: section.parent,
                nodes: section.end - section.start,
            }
        })
        .collect()
}

fn speaker_counts<'a>(nodes: impl Iterator<Item = &'a DialogueNode>) -> Vec<SpeakerCount> {
    let mut counts: Vec<SpeakerCount> = Vec::new();
    for speaker in nodes.filter_map(|node| node.speaker.as_ref()) {
        match counts.iter_mut().find(|count| count.speaker == *speaker) {
            Some(count) => count.lines += 1,
            None => counts.push(SpeakerCount {
                speaker: speaker.clone(),
                lines: 1,
            }),
        }
    }
    counts.sort_by(|left, right| {
        right
            .lines
            .cmp(&left.lines)
            .then_with(|| left.speaker.cmp(&right.speaker))
    });
    counts.truncate(SPEAKER_CAP);
    counts
}

/// Section headings, then the labels of enclosing nodes, outermost first.
fn context(parsed: &Parsed, node: &DialogueNode) -> Vec<String> {
    let mut path = Vec::new();
    let mut section = Some(node.section);
    while let Some(index) = section {
        let range = &parsed.sections[index];
        if let Some(heading) = &range.heading {
            path.push(heading.clone());
        }
        section = range.parent;
    }
    path.reverse();
    let mut ancestors = Vec::new();
    let mut parent = node.parent;
    while let Some(id) = parent {
        let ancestor = &parsed.nodes[id];
        ancestors.push(label(
            ancestor.kind,
            ancestor.speaker.as_deref(),
            &ancestor.text,
            ancestor.overhead,
        ));
        parent = ancestor.parent;
    }
    path.extend(ancestors.into_iter().rev());
    path
}

/// One node as a transcript line, without indentation.
fn label(kind: DialogueKind, speaker: Option<&str>, text: &str, overhead: bool) -> String {
    let body = match (kind, speaker) {
        (DialogueKind::Line, Some(speaker)) => format!("{speaker}: {text}"),
        (DialogueKind::Line | DialogueKind::Action | DialogueKind::Text, _) => text.to_string(),
        (kind, _) => format!("[{}] {text}", kind.label()),
    };
    if overhead {
        format!("{body} [overhead]")
    } else {
        body
    }
}

fn render(parsed: &Parsed, sections: &[usize]) -> String {
    let mut text = String::new();
    for &index in sections {
        let section = &parsed.sections[index];
        if let Some(heading) = &section.heading {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&"#".repeat(section.level));
            text.push(' ');
            text.push_str(heading);
            text.push('\n');
        }
        for node in parsed.nodes[section.start..section.end]
            .iter()
            .filter(|node| node.section == index)
        {
            for _ in 0..node.depth {
                text.push_str("  ");
            }
            text.push_str(&label(
                node.kind,
                node.speaker.as_deref(),
                &node.text,
                node.overhead,
            ));
            text.push('\n');
        }
    }
    text
}

/// At most `cap` characters of `text` from character `offset`, ending at a line break
/// when the text continues, plus the offset to continue from.
fn window(text: &str, offset: usize, cap: usize) -> (&str, Option<usize>) {
    let start = text
        .char_indices()
        .nth(offset)
        .map_or(text.len(), |(index, _)| index);
    let rest = &text[start..];
    match rest.char_indices().nth(cap) {
        None => (rest, None),
        Some((end, _)) => {
            let cut = rest[..end].rfind('\n').map_or(end, |newline| newline + 1);
            let slice = &rest[..cut];
            (slice, Some(offset + slice.chars().count()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body>
<section data-mw-section-id="0"><table class="messagebox" typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"Transcript"},"params":{"1":{"wt":"npc"}}}}]}'><tbody><tr><td>This page contains the dialogue of Hans.</td></tr></tbody></table>
<div class="seealso" typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"Transcript list"},"params":{"1":{"wt":"Hans"},"2":{"wt":"Duke Horacio"}}}}]}'>This transcript involves dialogue with Hans, Duke Horacio.</div></section>
<section data-mw-section-id="1"><h2>Standard dialogue</h2>
<ul><li><b>Hans:</b> Hello. What are you doing here?</li>
<li><i typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"tselect"},"params":{"1":{"wt":"Select an Option"}}}}]}'>Select an Option</i></li>
<li><div class="transcript-opt" typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"topt"},"params":{"1":{"wt":"I&#39;m looking for whoever is in charge."}}}}]}'>I'm looking for whoever is in charge.</div>
<ul><li><b>Player:</b> I'm looking for whoever is in charge.</li>
<li><i typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"tcond"},"params":{"1":{"wt":"If the player is a member:"}}}}]}'>If the player is a member:</i>
<ul><li><b>Hans:</b> Talk to the Duke<sup class="noprint">[sic]</sup>.</li>
<li><i typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"tact"},"params":{"1":{"wt":"end"}}}}]}'>(End of dialogue)</i></li></ul></li></ul></li>
<li><b>Hans:</b> <span typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"overhead"},"params":{"1":{"wt":"Help!"}}}}]}'>Help!</span></li></ul>
<section data-mw-section-id="2"><h3>After the quest</h3>
<ul><li><div class="quest-action" typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"qact"},"params":{"1":{"wt":"Hans runs away"}}}}]}'>Hans runs away</div></li></ul></section></section>
</body></html>"#;

    #[test]
    fn transcript_structure_keeps_options_conditions_and_speakers() {
        let parsed = parse(PAGE).unwrap();
        assert_eq!(parsed.transcript_type.as_deref(), Some("npc"));
        assert_eq!(parsed.involves, ["Hans", "Duke Horacio"]);
        let shape = parsed
            .nodes
            .iter()
            .map(|node| {
                (
                    node.kind,
                    node.depth,
                    node.parent,
                    node.speaker.as_deref(),
                    node.text.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            shape,
            [
                (
                    DialogueKind::Line,
                    0,
                    None,
                    Some("Hans"),
                    "Hello. What are you doing here?"
                ),
                (DialogueKind::Select, 0, None, None, "Select an Option"),
                (
                    DialogueKind::Option,
                    0,
                    None,
                    None,
                    "I'm looking for whoever is in charge."
                ),
                (
                    DialogueKind::Line,
                    1,
                    Some(2),
                    Some("Player"),
                    "I'm looking for whoever is in charge."
                ),
                (
                    DialogueKind::Condition,
                    1,
                    Some(2),
                    None,
                    "If the player is a member:"
                ),
                (
                    DialogueKind::Line,
                    2,
                    Some(4),
                    Some("Hans"),
                    "Talk to the Duke."
                ),
                (DialogueKind::Action, 2, Some(4), None, "(End of dialogue)"),
                (DialogueKind::Line, 0, None, Some("Hans"), "Help!"),
                (DialogueKind::Event, 0, None, None, "Hans runs away"),
            ]
        );
        assert!(parsed.nodes[7].overhead);
        assert_eq!(parsed.nodes[8].section, 2);
    }

    #[test]
    fn rendering_indents_children_and_section_selection_includes_subsections() {
        let parsed = parse(PAGE).unwrap();
        let text = render(&parsed, &selection(&parsed, Some(1)).unwrap());
        assert_eq!(
            text,
            "## Standard dialogue\n\
             Hans: Hello. What are you doing here?\n\
             [Select] Select an Option\n\
             [Option] I'm looking for whoever is in charge.\n\
             \x20 Player: I'm looking for whoever is in charge.\n\
             \x20 [Condition] If the player is a member:\n\
             \x20   Hans: Talk to the Duke.\n\
             \x20   (End of dialogue)\n\
             Hans: Help! [overhead]\n\
             \n### After the quest\n\
             [Event] Hans runs away\n"
        );
        assert_eq!(selection(&parsed, Some(2)).unwrap(), [2]);
        assert!(selection(&parsed, Some(3)).is_err());
    }

    #[test]
    fn filtered_matches_carry_their_option_and_condition_path() {
        let parsed = parse(PAGE).unwrap();
        let node = &parsed.nodes[5];
        assert_eq!(
            context(&parsed, node),
            [
                "Standard dialogue",
                "[Option] I'm looking for whoever is in charge.",
                "[Condition] If the player is a member:",
            ]
        );
    }

    #[test]
    fn windows_end_on_line_breaks_and_continue_from_the_cut() {
        let text = "alpha\nbeta\ngamma\n";
        assert_eq!(window(text, 0, 8), ("alpha\n", Some(6)));
        assert_eq!(window(text, 6, 8), ("beta\n", Some(11)));
        assert_eq!(window(text, 11, 8), ("gamma\n", None));
        assert_eq!(window("abcdefgh", 0, 3), ("abc", Some(3)));
    }

    const QUEST: &str = r#"<html><body>
<section data-mw-section-id="0"><div class="seealso" typeof="mw:Transclusion" data-mw='{"parts":[{"template":{"target":{"wt":"Transcript list"},"params":{"1":{"wt":"Hans"}}}}]}'>This transcript involves dialogue with Hans.</div>
<ul><li><b>Hans:</b> Whoever is in charge</li>
<li><b>Player:</b> Nice hat, Hans’s hat.</li></ul></section>
</body></html>"#;

    fn database(pages: &[(i64, &str, &str)]) -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE pages(id INTEGER PRIMARY KEY, source_kind TEXT NOT NULL, namespace INTEGER NOT NULL, title TEXT NOT NULL, raw_content_zstd BLOB NOT NULL);
                 CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
        for (id, title, html) in pages {
            connection
                .execute(
                    "INSERT INTO pages VALUES (?1, 'wiki', ?2, ?3, ?4)",
                    params![
                        id,
                        NAMESPACE,
                        title,
                        zstd::stream::encode_all(html.as_bytes(), 1).unwrap()
                    ],
                )
                .unwrap();
        }
        connection
    }

    fn find(
        connection: &Connection,
        query: Option<&str>,
        speaker: Option<&str>,
    ) -> Vec<(String, String, Vec<String>)> {
        search(
            connection,
            &DialogueSearch {
                query,
                speaker,
                offset: 0,
                limit: DEFAULT_SEARCH_LIMIT,
            },
        )
        .unwrap()
        .0
        .into_iter()
        .map(|(_, found)| (found.title, found.text, found.context))
        .collect()
    }

    #[test]
    fn dialogue_cache_finds_lines_across_transcripts_with_their_paths_and_participants() {
        let mut connection =
            database(&[(1, "Transcript:Hans", PAGE), (2, "Transcript:Zed", QUEST)]);
        let request = DialogueSearch {
            query: Some("in charge"),
            speaker: None,
            offset: 0,
            limit: 1,
        };
        assert!(search(&connection, &request).is_err());
        assert_eq!(related_transcripts(&connection, "Hans", 1).unwrap(), None);

        create_schema(&connection).unwrap();
        let transaction = connection.transaction().unwrap();
        assert_eq!(rebuild(&transaction).unwrap(), (2, 11));
        transaction.commit().unwrap();

        let looking = "I'm looking for whoever is in charge.".to_string();
        let standard = "Standard dialogue".to_string();
        assert_eq!(
            find(&connection, Some("whoever  is IN charge"), None),
            [
                (
                    "Transcript:Zed".to_string(),
                    "Whoever is in charge".to_string(),
                    vec![]
                ),
                (
                    "Transcript:Hans".to_string(),
                    looking.clone(),
                    vec![standard.clone()]
                ),
                (
                    "Transcript:Hans".to_string(),
                    looking.clone(),
                    vec![standard, format!("[Option] {looking}")]
                ),
            ]
        );
        assert_eq!(
            find(&connection, Some("I’m looking"), Some("PLAYER")).len(),
            1
        );
        assert_eq!(
            find(&connection, Some("Hans's hat"), None)[0].1,
            "Nice hat, Hans’s hat."
        );
        assert_eq!(find(&connection, None, Some("hans")).len(), 4);
        let (page, total) = search(
            &connection,
            &DialogueSearch {
                offset: 2,
                ..request
            },
        )
        .unwrap();
        assert_eq!((page.len(), total), (1, 3));
        assert!(find_error(&connection, Some("in")).contains("at least 3"));
        assert!(find_error(&connection, None).contains("query and/or speaker"));
        assert_eq!(
            related_transcripts(&connection, "hans", 1).unwrap(),
            Some(vec!["Transcript:Zed".to_string()])
        );
    }

    fn find_error(connection: &Connection, query: Option<&str>) -> String {
        search(
            connection,
            &DialogueSearch {
                query,
                speaker: None,
                offset: 0,
                limit: 1,
            },
        )
        .unwrap_err()
        .to_string()
    }
}
