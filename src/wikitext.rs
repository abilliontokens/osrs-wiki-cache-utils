//! Shared readers for stored Wiki pages: wikitext parameter values rendered as display
//! text, versioned infobox parameters, Parsoid DOM text, and rendered table cells.

use anyhow::Result;
use parsoid::{Wikicode, node::Wikinode, prelude::*};
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value};

use crate::extract::{compact_space, direct_rows, tag_name};
use crate::index::Provenance;

/// A resolved Wiki page handed to the page parsers.
pub(crate) struct WikiPage {
    pub title: String,
    pub url: String,
    pub provenance: Provenance,
}

/// Accepts a title, its underscore form, or a full Wiki page URL.
pub(crate) fn normalize_title(input: &str) -> String {
    let trimmed = input.trim();
    let path = [crate::WIKI_ORIGIN, "http://oldschool.runescape.wiki"]
        .iter()
        .find_map(|origin| trimmed.strip_prefix(origin))
        .and_then(|rest| rest.strip_prefix("/w/"));
    let title = match path {
        Some(path) => {
            let path = path.split(['?', '#']).next().unwrap_or(path);
            percent_decode_str(path).decode_utf8_lossy().into_owned()
        }
        None => trimmed.to_string(),
    };
    compact_space(&title.replace('_', " "))
}

/// One template call from Parsoid `data-mw`, named in lowercase with spaces.
pub(crate) struct TemplateCall {
    pub name: String,
    /// The `{{Switch infobox}}` tab label, for a template nested in one of its tabs.
    pub switch: Option<String>,
    params: Map<String, Value>,
}

impl TemplateCall {
    fn from_value(template: &Value) -> Option<Self> {
        let (name, params) = crate::spawns::template_parts(template)?;
        Some(Self {
            name: name.replace('_', " "),
            switch: template
                .get("switch")
                .and_then(Value::as_str)
                .map(str::to_string),
            params: params.clone(),
        })
    }

    /// Trimmed raw wikitext of a parameter: the exact key, else a case-insensitive match.
    pub fn raw(&self, key: &str) -> Option<&str> {
        let value = self.params.get(key).or_else(|| {
            self.params
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| value)
        })?;
        value.get("wt")?.as_str().map(str::trim)
    }

    /// Display text of a parameter, or `None` when it is blank after cleanup.
    pub fn text(&self, key: &str) -> Option<String> {
        self.raw(key).map(clean).filter(|text| !text.is_empty())
    }

    /// Raw `keyN` for version `N` when present, else the shared `key`.
    pub fn versioned(&self, key: &str, version: Option<usize>) -> Option<&str> {
        version
            .and_then(|number| self.raw(&format!("{key}{number}")))
            .or_else(|| self.raw(key))
    }

    /// Display text of `keyN` for version `N`, else of the shared `key`.
    pub fn versioned_text(&self, key: &str, version: Option<usize>) -> Option<String> {
        self.versioned(key, version)
            .map(clean)
            .filter(|text| !text.is_empty())
    }

    /// `(N, label)` for every `versionN` parameter, in numeric order.
    pub fn versions(&self) -> Vec<(usize, String)> {
        let mut versions = self
            .params
            .keys()
            .filter_map(|key| {
                let number = key.strip_prefix("version")?.parse().ok()?;
                Some((
                    number,
                    self.text(key)
                        .unwrap_or_else(|| format!("Version {number}")),
                ))
            })
            .collect::<Vec<_>>();
        versions.sort_by_key(|(number, _)| *number);
        versions
    }

    /// Raw values of the numbered parameters `1`, `2`, … in numeric order.
    pub fn positional(&self) -> Vec<&str> {
        let mut values = self
            .params
            .iter()
            .filter_map(|(key, value)| {
                Some((
                    key.parse::<usize>().ok()?,
                    value.get("wt")?.as_str()?.trim(),
                ))
            })
            .collect::<Vec<_>>();
        values.sort_by_key(|(number, _)| *number);
        values.into_iter().map(|(_, value)| value).collect()
    }
}

/// Every template call on a page, in document order.
pub(crate) fn page_templates(code: &Wikicode) -> Result<Vec<TemplateCall>> {
    let mut calls = Vec::new();
    for node in code.select("[data-mw]") {
        calls.extend(
            crate::spawns::node_templates(&node)?
                .iter()
                .filter_map(TemplateCall::from_value),
        );
    }
    Ok(calls)
}

/// Template calls transcluded by one node (a Parsoid transclusion root), if any.
pub(crate) fn node_templates(node: &Wikinode) -> Vec<TemplateCall> {
    if attribute(node, "data-mw").is_none() {
        return Vec::new();
    }
    crate::spawns::node_templates(node)
        .map(|templates| {
            templates
                .iter()
                .filter_map(TemplateCall::from_value)
                .collect()
        })
        .unwrap_or_default()
}

/// Plain display text of a wikitext value: comments, references, and unknown templates
/// dropped; links, common inline templates, markup, and entities rendered as text.
pub(crate) fn clean(value: &str) -> String {
    let text = strip_comments(value);
    let text = strip_references(&text);
    let text = expand_templates(&text);
    let text = render_links(&text);
    let text = strip_tags(&text);
    let text = decode_entities(&text);
    compact_space(&text.replace("'''", "").replace("''", ""))
}

/// The target title when a value is exactly one internal link, like `[[Foo|bar]]`;
/// comments and templates around the link are ignored.
pub(crate) fn sole_link_target(value: &str) -> Option<String> {
    let value = expand_templates(&strip_references(&strip_comments(value)));
    let inner = value.trim().strip_prefix("[[")?.strip_suffix("]]")?;
    if inner.contains("[[") || inner.contains("]]") {
        return None;
    }
    let target = inner.split('|').next()?.split('#').next()?;
    let target = compact_space(&target.replace('_', " "));
    let target = target.trim_start_matches(':');
    (!target.is_empty() && !target.contains(':')).then(|| target.to_string())
}

/// A number from a wikitext value such as `1,000`, `+82`, or `0.453`.
pub(crate) fn number(value: &str) -> Option<f64> {
    let text = clean(value).replace(',', "");
    let text = text.trim().trim_start_matches('+');
    if text.is_empty() {
        return None;
    }
    text.parse::<f64>().ok().filter(|number| number.is_finite())
}

/// A whole number from a wikitext value; `None` for fractions and non-numbers.
pub(crate) fn integer(value: &str) -> Option<i64> {
    number(value)
        .filter(|number| number.fract() == 0.0 && number.abs() < 9.0e15)
        .map(|number| number as i64)
}

/// `Yes…` is true and `No`/`None` false; anything else is unknown.
pub(crate) fn yes_no(value: &str) -> Option<bool> {
    let text = clean(value).to_ascii_lowercase();
    if text.starts_with("yes") {
        Some(true)
    } else if text == "no"
        || text == "none"
        || text.starts_with("no ")
        || text.starts_with("no,")
        || text.starts_with("no(")
    {
        Some(false)
    } else {
        None
    }
}

/// Rendered text of a DOM subtree, whitespace-compacted. Images, styles, metadata,
/// reference markers, and `[sic]`-style editorial superscripts are skipped.
pub(crate) fn node_text(node: &Wikinode) -> String {
    let mut text = String::new();
    push_text(node, &mut text);
    compact_space(&text)
}

/// Rendered text of several sibling nodes, as one whitespace-compacted string.
pub(crate) fn nodes_text<'a>(nodes: impl IntoIterator<Item = &'a Wikinode>) -> String {
    let mut text = String::new();
    for node in nodes {
        push_text(node, &mut text);
    }
    compact_space(&text)
}

fn push_text(node: &Wikinode, out: &mut String) {
    if let Some(text) = node.as_text() {
        out.push_str(&text.borrow());
        return;
    }
    let Some(element) = node.as_element() else {
        return;
    };
    let block = match element.name.local.as_ref() {
        "style" | "script" | "link" | "meta" | "figure" | "img" | "noscript" => return,
        "br" => {
            out.push(' ');
            return;
        }
        "sup" if has_class(node, "noprint") || has_class(node, "reference") => return,
        "p" | "div" | "li" | "dd" | "dt" | "tr" | "td" | "th" | "table" | "ul" | "ol" => true,
        _ => false,
    };
    if has_class(node, "mw-editsection") {
        return;
    }
    for child in node.children() {
        push_text(&child, out);
    }
    if block {
        out.push(' ');
    }
}

/// An attribute value of an element node.
pub(crate) fn attribute(node: &Wikinode, name: &str) -> Option<String> {
    node.as_element()?
        .attributes
        .borrow()
        .get(name)
        .map(str::to_string)
}

/// Whether an element's `class` list contains `class`.
pub(crate) fn has_class(node: &Wikinode, class: &str) -> bool {
    node.as_element().is_some_and(|element| {
        element
            .attributes
            .borrow()
            .get("class")
            .is_some_and(|classes| classes.split_ascii_whitespace().any(|name| name == class))
    })
}

/// Whether a node is an element with the given tag name.
pub(crate) fn is_tag(node: &Wikinode, tag: &str) -> bool {
    node.as_element()
        .is_some_and(|element| element.name.local.as_ref() == tag)
}

/// The level of an `h1`–`h6` heading element.
pub(crate) fn heading_level(node: &Wikinode) -> Option<usize> {
    let tag = tag_name(node)?;
    let level = tag.strip_prefix('h')?.parse().ok()?;
    (1..=6).contains(&level).then_some(level)
}

/// Headings of every Parsoid section enclosing `node`, outermost first.
pub(crate) fn section_path(node: &Wikinode) -> Vec<String> {
    let mut path = node
        .ancestors()
        .filter(|ancestor| is_tag(ancestor, "section"))
        .filter_map(|section| {
            let heading = section
                .children()
                .find(|child| heading_level(child).is_some())?;
            Some(node_text(&heading)).filter(|text| !text.is_empty())
        })
        .collect::<Vec<_>>();
    path.reverse();
    path
}

/// The first internal link under a node: `(target title, link text)`.
pub(crate) fn first_link(node: &Wikinode) -> Option<(String, String)> {
    let link = node.select_first("a[rel~=\"mw:WikiLink\"]")?;
    let title = attribute(&link, "title").or_else(|| {
        attribute(&link, "href").map(|href| {
            let path = href.trim_start_matches("./");
            let path = path.split('#').next().unwrap_or(path);
            percent_decode_str(path)
                .decode_utf8_lossy()
                .replace('_', " ")
        })
    })?;
    Some((title, node_text(&link)))
}

/// A rendered wikitable: lowercase header labels and the `th`/`td` cells of each data row.
pub(crate) struct RenderedTable {
    pub node: Wikinode,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<Wikinode>>,
}

impl RenderedTable {
    /// Column index of a lowercase header label.
    pub fn column(&self, header: &str) -> Option<usize> {
        self.headers.iter().position(|label| label == header)
    }
}

/// Every table on the page whose first row is made only of `th` header cells.
pub(crate) fn rendered_tables(code: &Wikicode) -> Vec<RenderedTable> {
    code.select("table")
        .into_iter()
        .filter_map(|table| {
            let mut rows = direct_rows(&table).into_iter().map(|row| {
                row.children()
                    .filter(|cell| is_tag(cell, "th") || is_tag(cell, "td"))
                    .collect::<Vec<_>>()
            });
            let header = rows.next()?;
            if header.is_empty() || !header.iter().all(|cell| is_tag(cell, "th")) {
                return None;
            }
            let headers = header
                .iter()
                .map(|cell| node_text(cell).to_lowercase())
                .collect();
            let rows = rows
                .filter(|cells| cells.iter().any(|cell| is_tag(cell, "td")))
                .collect();
            Some(RenderedTable {
                node: table,
                headers,
                rows,
            })
        })
        .collect()
}

fn strip_comments(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn strip_references(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = find_ascii_case(rest, "<ref") {
        let after = &rest[start + 4..];
        if !after.starts_with(|character: char| {
            character == '>' || character == '/' || character.is_whitespace()
        }) {
            out.push_str(&rest[..start + 4]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..start]);
        let Some(tag_end) = after.find('>') else {
            return out;
        };
        if after[..tag_end].ends_with('/') {
            rest = &after[tag_end + 1..];
        } else {
            let body = &after[tag_end + 1..];
            rest = find_ascii_case(body, "</ref>").map_or("", |end| &body[end + 6..]);
        }
    }
    out.push_str(rest);
    out
}

fn find_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn expand_templates(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = closing(after, b'{', b'}') else {
            return out;
        };
        out.push_str(&render_template(&after[..end]));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Byte offset of the doubled `close` that ends a construct opened just before `value`.
fn closing(value: &str, open: u8, close: u8) -> Option<usize> {
    let bytes = value.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == open && bytes[index + 1] == open {
            depth += 1;
            index += 2;
        } else if bytes[index] == close && bytes[index + 1] == close {
            if depth == 0 {
                return Some(index);
            }
            depth -= 1;
            index += 2;
        } else {
            index += 1;
        }
    }
    None
}

/// Splits on `separator` outside nested `{{…}}` and `[[…]]`.
fn split_top_level(value: &str, separator: u8) -> Vec<&str> {
    let bytes = value.as_bytes();
    let mut parts = Vec::new();
    let (mut depth, mut start, mut index) = (0usize, 0, 0);
    while index < bytes.len() {
        match &bytes[index..] {
            [b'{', b'{', ..] | [b'[', b'[', ..] => {
                depth += 1;
                index += 2;
            }
            [b'}', b'}', ..] | [b']', b']', ..] => {
                depth = depth.saturating_sub(1);
                index += 2;
            }
            [byte, ..] if *byte == separator && depth == 0 => {
                parts.push(&value[start..index]);
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    parts.push(&value[start..]);
    parts
}

/// One top-level template call inside a wikitext value.
pub(crate) struct InlineTemplate<'a> {
    /// Lowercase name with spaces and no `Template:` prefix.
    pub name: String,
    pub positional: Vec<&'a str>,
    pub named: Vec<(&'a str, &'a str)>,
}

/// The top-level template calls in a wikitext value, in order.
pub(crate) fn inline_templates(value: &str) -> Vec<InlineTemplate<'_>> {
    let mut calls = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = closing(after, b'{', b'}') else {
            break;
        };
        calls.push(template_call(&after[..end]));
        rest = &after[end + 2..];
    }
    calls
}

fn template_call(inner: &str) -> InlineTemplate<'_> {
    let parts = split_top_level(inner, b'|');
    let name = compact_space(&parts[0].replace('_', " ")).to_ascii_lowercase();
    let name = match name.strip_prefix("template:") {
        Some(bare) => bare.trim_start().to_string(),
        None => name,
    };
    let mut positional = Vec::new();
    let mut named = Vec::new();
    for part in parts[1..].iter().copied() {
        match part.split_once('=') {
            Some((key, value)) if !key.trim().is_empty() && !key.contains(['{', '[', '<']) => {
                named.push((key.trim(), value));
            }
            _ => positional.push(part),
        }
    }
    InlineTemplate {
        name,
        positional,
        named,
    }
}

fn render_template(inner: &str) -> String {
    let call = template_call(inner);
    let argument = |index: usize| {
        call.positional
            .get(index)
            .map(|value| expand_templates(value).trim().to_string())
    };
    let named_argument = |key: &str| {
        call.named
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| expand_templates(value).trim().to_string())
    };
    match call.name.as_str() {
        "scp" => {
            let skill = argument(0).unwrap_or_default();
            let skill = if skill.eq_ignore_ascii_case("quest") {
                "Quest points".to_string()
            } else {
                skill
            };
            match argument(1).filter(|level| !level.is_empty()) {
                Some(level) => format!("{level} {skill}"),
                None => skill,
            }
        }
        "coins" => argument(0)
            .map(|amount| format!("{amount} coins"))
            .unwrap_or_default(),
        "plink" | "plinkp" | "plinkt" | "plinkd" => named_argument("txt")
            .filter(|text| !text.is_empty())
            .or_else(|| argument(0))
            .unwrap_or_default(),
        "!" => "|".to_string(),
        "=" => "=".to_string(),
        "na" | "n/a" => "N/A".to_string(),
        "nowrap" | "nobr" | "small" | "big" | "tooltip" | "kbd" => argument(0).unwrap_or_default(),
        "colour" | "color" => call
            .positional
            .last()
            .map(|value| expand_templates(value).trim().to_string())
            .unwrap_or_default(),
        "floornumber" => named_argument("uk")
            .and_then(|floor| floor.parse::<u32>().ok())
            .map(|floor| {
                floor_name(
                    floor,
                    named_argument("caps").as_deref().and_then(yes_no) == Some(true),
                )
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// How `{{FloorNumber|uk=N}}` reads: the British floor name the Wiki shows first,
/// such as `ground floor` or `1st floor`.
fn floor_name(floor: u32, caps: bool) -> String {
    if floor == 0 {
        return if caps { "Ground floor" } else { "ground floor" }.to_string();
    }
    let suffix = match (floor % 10, floor % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{floor}{suffix} floor")
}

fn render_links(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("[[") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = closing(after, b'[', b']') else {
            out.push_str(after);
            rest = "";
            break;
        };
        out.push_str(&link_label(&after[..end]));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    render_external_links(&out)
}

fn link_label(inner: &str) -> String {
    let target = inner.split('|').next().unwrap_or(inner).trim();
    let namespace = target.to_ascii_lowercase();
    if ["file:", "image:", "media:", "category:"]
        .iter()
        .any(|prefix| namespace.starts_with(prefix))
    {
        return String::new();
    }
    match inner.split_once('|') {
        Some((_, label)) if !label.trim().is_empty() => render_links(label),
        _ => target.trim_start_matches(':').replace('_', " "),
    }
}

fn render_external_links(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('[') {
        let after = &rest[start + 1..];
        let external = ["http://", "https://", "//"]
            .iter()
            .any(|scheme| after.starts_with(scheme));
        match (external, after.find(']')) {
            (true, Some(end)) => {
                out.push_str(&rest[..start]);
                if let Some((_, label)) = after[..end].split_once(' ') {
                    out.push_str(label);
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str(&rest[..=start]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn strip_tags(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let tag = after
            .starts_with(|character: char| character.is_ascii_alphabetic() || character == '/');
        match (tag, after.find('>')) {
            (true, Some(end)) => {
                if after[..end]
                    .trim_start_matches('/')
                    .to_ascii_lowercase()
                    .starts_with("br")
                {
                    out.push(' ');
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_entities(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let decoded = after
            .find(';')
            .filter(|end| *end <= 10)
            .and_then(|end| Some((entity(&after[..end])?, end)));
        match decoded {
            Some((character, end)) => {
                out.push(character);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    Some(match name {
        "nbsp" => ' ',
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "ndash" => '–',
        "mdash" => '—',
        "minus" => '−',
        "times" => '×',
        "hellip" => '…',
        _ => {
            let code = name.strip_prefix('#')?;
            let value = match code.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => code.parse().ok()?,
            };
            char::from_u32(value)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_renders_links_templates_and_markup() {
        assert_eq!(
            clean("At least 12 [[nail]]s ('''Note:''' bring more)<!-- hidden -->"),
            "At least 12 nails (Note: bring more)"
        );
        assert_eq!(
            clean("{{SCP|Agility|36|link=yes}} {{Boostable|no}}"),
            "36 Agility"
        );
        assert_eq!(clean("{{SCP|Quest|200|link=yes}}"), "200 Quest points");
        assert_eq!(
            clean("[[Barbarian_Training#Pyre_ships|pyre ship]] [[File:X.png|20px]]"),
            "pyre ship"
        );
        assert_eq!(
            clean("Yes{{efn|May only be [[equip]]ped}}<ref name=\"a\">note</ref>"),
            "Yes"
        );
        assert_eq!(clean("{{Coins|100}} &amp; more"), "100 coins & more");
    }

    #[test]
    fn sole_link_target_requires_exactly_one_link() {
        assert_eq!(
            sole_link_target("[[Legends' Quest]] {{Questreqstart|yes}}").as_deref(),
            Some("Legends' Quest")
        );
        assert_eq!(
            sole_link_target("[[Dream_Mentor|the Dream Mentor]]").as_deref(),
            Some("Dream Mentor")
        );
        assert_eq!(sole_link_target("100 [[Kudos]]"), None);
        assert_eq!(sole_link_target("[[A]] and [[B]]"), None);
    }

    #[test]
    fn numbers_and_flags_tolerate_wiki_formatting() {
        assert_eq!(integer("+82"), Some(82));
        assert_eq!(integer("1,000"), Some(1000));
        assert_eq!(integer("0.453"), None);
        assert_eq!(number("0.453"), Some(0.453));
        assert_eq!(integer("N/A"), None);
        assert_eq!(yes_no("Yes (manually)"), Some(true));
        assert_eq!(yes_no("None"), Some(false));
        assert_eq!(yes_no("[[Dragon Slayer I]]"), None);
    }

    #[test]
    fn titles_accept_wiki_urls() {
        assert_eq!(
            normalize_title("https://oldschool.runescape.wiki/w/Transcript:Wise_Old_Man"),
            "Transcript:Wise Old Man"
        );
        assert_eq!(
            normalize_title("https://oldschool.runescape.wiki/w/Legends%27_Quest#Details"),
            "Legends' Quest"
        );
        assert_eq!(normalize_title(" Ducks? "), "Ducks?");
    }
}
