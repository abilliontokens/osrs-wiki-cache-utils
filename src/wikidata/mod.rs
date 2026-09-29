//! Structured quest, item, monster, and acquisition facts read from stored Wiki pages.

mod items;
mod monsters;
mod quests;

use parsoid::{node::Wikinode, prelude::*};
use schemars::JsonSchema;
use serde::Serialize;

use crate::wikitext::{
    RenderedTable, TemplateCall, attribute, clean, is_tag, node_text, nodes_text,
};

pub use items::{DropSourcesOutput, ItemInfoOutput, ItemSourcesOutput, ShopsOutput};
pub(crate) use items::{drop_sources, item_info, item_sources, shops};
pub use monsters::MonsterInfoOutput;
pub(crate) use monsters::monster_info;
pub use quests::QuestRequirementsOutput;
pub(crate) use quests::quest_requirements;

/// Largest page or category size a caller may request.
const MAX_LIMIT: usize = 100;
/// Most versions resolved from one infobox.
const VERSION_CAP: usize = 50;

/// The first entries of one acquisition category, with the category's full size.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SourceCategory<T> {
    /// Up to `perCategoryLimit` entries, in page order.
    pub results: Vec<T>,
    /// Entries in the whole category.
    pub total: usize,
    /// Whether `results` leaves entries out.
    pub truncated: bool,
}

impl<T> SourceCategory<T> {
    fn first(mut entries: Vec<T>, limit: usize) -> Self {
        let total = entries.len();
        entries.truncate(limit);
        Self {
            results: entries,
            total,
            truncated: total > limit,
        }
    }
}

/// One page of table rows.
struct Paged<T> {
    rows: Vec<T>,
    total: usize,
    limit: usize,
    next_offset: Option<usize>,
}

/// Rows `offset..offset + limit`, with `limit` clamped to `1..=MAX_LIMIT`.
fn paginate<T>(rows: Vec<T>, limit: usize, offset: usize) -> Paged<T> {
    let limit = clamp_limit(limit);
    let total = rows.len();
    let rows: Vec<T> = rows.into_iter().skip(offset).take(limit).collect();
    let end = offset.saturating_add(rows.len());
    Paged {
        rows,
        total,
        limit,
        next_offset: (end < total).then_some(end),
    }
}

fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_LIMIT)
}

/// Every version slot of some infoboxes, uncapped, as `(infobox, N, label)`: one per
/// `versionN`, or one unversioned slot. Inside a `{{Switch infobox}}` tab the label is
/// the tab label, or `"<tab> - <version>"` when the tab's infobox has versions too.
fn infobox_slots<'a>(
    infoboxes: &[&'a TemplateCall],
) -> Vec<(&'a TemplateCall, Option<usize>, Option<String>)> {
    let mut slots = Vec::new();
    for &infobox in infoboxes {
        let versions = infobox.versions();
        if versions.is_empty() {
            slots.push((infobox, None, infobox.switch.clone()));
            continue;
        }
        slots.extend(versions.into_iter().map(|(number, label)| {
            let label = match &infobox.switch {
                Some(tab) => format!("{tab} - {label}"),
                None => label,
            };
            (infobox, Some(number), Some(label))
        }));
    }
    slots
}

/// The first `VERSION_CAP` slots, warning when some are left out.
fn capped<T>(mut slots: Vec<T>, warnings: &mut Vec<String>) -> Vec<T> {
    if slots.len() > VERSION_CAP {
        warnings.push(format!(
            "Showing the first {VERSION_CAP} of {} infobox versions.",
            slots.len()
        ));
        slots.truncate(VERSION_CAP);
    }
    slots
}

/// Whether a table's leading header labels are exactly `expected`.
fn has_headers(table: &RenderedTable, expected: &[&str]) -> bool {
    table.headers.len() >= expected.len()
        && table
            .headers
            .iter()
            .zip(expected)
            .all(|(header, expected)| header == expected)
}

fn not_applicable(text: &str) -> bool {
    text.eq_ignore_ascii_case("N/A")
}

/// Rendered text of a table cell; `None` when blank or `N/A`.
fn cell_value(cell: &Wikinode) -> Option<String> {
    Some(node_text(cell)).filter(|text| !text.is_empty() && !not_applicable(text))
}

/// Rendered text of a cell without its `(m)`/`(f)` membership subscripts.
fn text_without_subscripts(cell: &Wikinode) -> String {
    let children = cell
        .children()
        .filter(|child| !is_tag(child, "sub"))
        .collect::<Vec<_>>();
    nodes_text(&children)
}

/// Drop chance in percent from a rendered rarity cell. Multi-roll rarities such as
/// `2 × 0.336` give the expected drops per kill in percent.
fn drop_percent(cell: &Wikinode) -> Option<f64> {
    let value = attribute(
        &cell.select_first("[data-drop-percent]")?,
        "data-drop-percent",
    )?;
    let mut percent = 1.0;
    for factor in value.split('×') {
        percent *= factor.trim().replace(',', "").parse::<f64>().ok()?;
    }
    Some((percent * 1e6).round() / 1e6).filter(|percent| percent.is_finite())
}

/// The trimmed, non-empty items of a comma-separated display value.
fn comma_list(value: Option<String>) -> Vec<String> {
    value
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// Game ids from an infobox `id` value such as `1127` or `415,416`.
fn ids(value: Option<&str>) -> Vec<u32> {
    value
        .map(clean)
        .iter()
        .flat_map(|value| value.split(','))
        .filter_map(|id| id.trim().parse().ok())
        .collect()
}

#[cfg(test)]
mod fixtures {
    use serde_json::{Map, Value, json};

    use crate::index::Provenance;
    use crate::wikitext::WikiPage;

    pub(super) fn page(title: &str) -> WikiPage {
        WikiPage {
            title: title.to_string(),
            url: format!(
                "https://oldschool.runescape.wiki/w/{}",
                title.replace(' ', "_")
            ),
            provenance: Provenance {
                sources: Vec::new(),
                attribution: String::new(),
                license: String::new(),
                license_url: String::new(),
                transformed: true,
                snapshot_date: String::new(),
            },
        }
    }

    /// A Parsoid transclusion element calling `template` with `params`.
    pub(super) fn transclusion(template: &str, params: &[(&str, &str)]) -> String {
        let params = params
            .iter()
            .map(|(key, value)| (key.to_string(), json!({ "wt": value })))
            .collect::<Map<String, Value>>();
        let data = json!({ "parts": [{ "template": { "target": { "wt": template }, "params": params } }] });
        let data = data
            .to_string()
            .replace('&', "&amp;")
            .replace('"', "&quot;");
        format!("<div typeof=\"mw:Transclusion\" data-mw=\"{data}\"></div>")
    }
}
