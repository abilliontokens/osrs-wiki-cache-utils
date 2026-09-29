//! Item facts from `Infobox Item` and `Infobox Bonuses`, and where an item comes from:
//! the Drop sources and Store locations list tables the Wiki rendered on the item's page,
//! its `Recipe` templates, and its ground spawns.

use anyhow::{Result, bail};
use parsoid::{Wikicode, node::Wikinode, prelude::*};
use schemars::JsonSchema;
use serde::Serialize;

use super::{
    SourceCategory, capped, cell_value, clamp_limit, comma_list, drop_percent, has_headers, ids,
    infobox_slots, paginate, text_without_subscripts,
};
use crate::index::Provenance;
use crate::spawns::PageSpawn;
use crate::wikitext::{
    RenderedTable, TemplateCall, WikiPage, attribute, clean, first_link, has_class, integer,
    node_text, nodes_text, number, page_templates, rendered_tables, yes_no,
};

/// Equipment bonuses from `Infobox Bonuses`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ItemBonuses {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_stab: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_slash: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_crush: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_magic: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_ranged: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defence_stab: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defence_slash: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defence_crush: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defence_magic: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defence_ranged: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub melee_strength: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged_strength: Option<i64>,
    /// Magic damage bonus in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magic_damage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prayer: Option<i64>,
    /// Equipment slot, such as `head`, `weapon`, or `2h`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// Weapon attack speed in game ticks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_speed: Option<i64>,
    /// Weapon attack range in tiles, or a label such as `staff`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_range: Option<String>,
    /// Weapon combat style category, such as `Slash Sword`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub combat_style: Option<String>,
}

/// One `Infobox Item` version with every field resolved for it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ItemVersion {
    /// Version label; absent on unversioned infoboxes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub name: String,
    /// Game item ids.
    pub ids: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub examine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tradeable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equipable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stackable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noteable: Option<bool>,
    /// Tradeable on the Grand Exchange.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quest_item: Option<bool>,
    /// The quest(s) the item belongs to, when the infobox names them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quest: Option<String>,
    /// Inventory options, such as `Wear` and `Drop`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// Store value in coins.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_alchemy: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_alchemy: Option<i64>,
    /// Weight in kilograms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// What destroying or dropping the item does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destroy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bonuses: Option<ItemBonuses>,
}

/// Normalized facts from an item page's infoboxes.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ItemInfoOutput {
    pub title: String,
    pub url: String,
    /// The page's opening paragraph.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub versions: Vec<ItemVersion>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// One row of an item's Drop sources table.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DropSource {
    /// The monster, activity, or container that drops the item.
    pub source: String,
    /// Wiki page of the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    /// The source's variant or drop table, such as `Drop table 2`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Members-only source.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub members: bool,
    /// Combat level(s) of the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rarity: Option<String>,
    /// Drop chance per kill in percent (expected drops for multi-roll rarities).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rarity_percent: Option<f64>,
}

/// One page of an item's complete Drop sources listing.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DropSourcesOutput {
    pub item: String,
    pub url: String,
    pub sources: Vec<DropSource>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// One row of an item's Store locations list table.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopSource {
    pub shop: String,
    /// Wiki page of the shop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Base stock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<String>,
    /// Restock time, such as `5m`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restock: Option<String>,
    /// Price the shop sells the item at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell_price: Option<String>,
    /// Price the shop buys the item at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Price change per item bought or sold, such as `3.0%`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_change_percent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<bool>,
}

/// One page of an item's complete Store locations list.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShopsOutput {
    pub item: String,
    pub url: String,
    pub shops: Vec<ShopSource>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// An item and how many of it a recipe uses or makes.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecipeAmount {
    pub name: String,
    pub quantity: String,
}

/// A skill a recipe needs and trains.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecipeSkill {
    pub skill: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experience: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boostable: Option<bool>,
}

/// One `Recipe` template: how an item is made.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Recipe {
    pub outputs: Vec<RecipeAmount>,
    pub materials: Vec<RecipeAmount>,
    pub skills: Vec<RecipeSkill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facilities: Option<String>,
    /// Game ticks per action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticks: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// A bounded overview of where an item comes from.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ItemSourcesOutput {
    pub item: String,
    pub url: String,
    pub per_category_limit: usize,
    pub drops: SourceCategory<DropSource>,
    pub shops: SourceCategory<ShopSource>,
    pub recipes: SourceCategory<Recipe>,
    pub ground_spawns: SourceCategory<PageSpawn>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// Every `Infobox Item` version on an item page (including those in `{{Switch infobox}}`
/// tabs), with its equipment bonuses.
pub(crate) fn item_info(page: WikiPage, html: &str) -> Result<ItemInfoOutput> {
    let code = Wikicode::new(html);
    let templates = page_templates(&code)?;
    let infoboxes = templates
        .iter()
        .filter(|template| template.name == "infobox item")
        .collect::<Vec<_>>();
    if infoboxes.is_empty() {
        bail!(
            "{} has no Infobox Item; use search_wiki to find the item page",
            page.title
        );
    }
    let mut warnings = Vec::new();
    let versions = capped(infobox_slots(&infoboxes), &mut warnings)
        .into_iter()
        .map(|(infobox, slot, label)| {
            // A switch tab's bonuses live in the same tab.
            let bonuses = templates.iter().find(|template| {
                template.name == "infobox bonuses" && template.switch == infobox.switch
            });
            item_version(infobox, bonuses, slot, label, &page.title)
        })
        .collect();
    Ok(ItemInfoOutput {
        description: lead_paragraph(&code),
        title: page.title,
        url: page.url,
        versions,
        warnings,
        provenance: page.provenance,
    })
}

/// Rows the Wiki's Drop sources query renders at most; a full table may be cut off.
const WIKI_DROP_ROWS: usize = 500;

fn drop_cap_warning(total: usize) -> Option<String> {
    (total == WIKI_DROP_ROWS).then(|| {
        format!(
            "The Wiki rendered exactly {WIKI_DROP_ROWS} drop sources, likely its display cap; sources beyond it are not in the snapshot."
        )
    })
}

/// One page of the item page's Drop sources rows.
pub(crate) fn drop_sources(
    page: WikiPage,
    html: &str,
    limit: usize,
    offset: usize,
) -> Result<DropSourcesOutput> {
    let rows = drop_rows(&Wikicode::new(html));
    let mut warnings = Vec::new();
    if rows.is_empty() {
        warnings.push(format!(
            "{} has no Drop sources table in the offline snapshot.",
            page.title
        ));
    }
    warnings.extend(drop_cap_warning(rows.len()));
    let paged = paginate(rows, limit, offset);
    if let Some(next) = paged.next_offset {
        warnings.push(format!(
            "Returned {} of {} sources; call again with offset={next} for more.",
            paged.rows.len(),
            paged.total
        ));
    }
    Ok(DropSourcesOutput {
        item: page.title,
        url: page.url,
        sources: paged.rows,
        total: paged.total,
        offset,
        limit: paged.limit,
        next_offset: paged.next_offset,
        warnings,
        provenance: page.provenance,
    })
}

/// One page of the item page's Store locations list rows.
pub(crate) fn shops(
    page: WikiPage,
    html: &str,
    limit: usize,
    offset: usize,
) -> Result<ShopsOutput> {
    let rows = shop_rows(&Wikicode::new(html));
    let mut warnings = Vec::new();
    if rows.is_empty() {
        warnings.push(format!(
            "{} has no Store locations list table in the offline snapshot.",
            page.title
        ));
    }
    let paged = paginate(rows, limit, offset);
    if let Some(next) = paged.next_offset {
        warnings.push(format!(
            "Returned {} of {} shops; call again with offset={next} for more.",
            paged.rows.len(),
            paged.total
        ));
    }
    Ok(ShopsOutput {
        item: page.title,
        url: page.url,
        shops: paged.rows,
        total: paged.total,
        offset,
        limit: paged.limit,
        next_offset: paged.next_offset,
        warnings,
        provenance: page.provenance,
    })
}

/// The first `per_category_limit` drops, shops, recipes, and ground spawns of an item.
pub(crate) fn item_sources(
    page: WikiPage,
    html: &str,
    ground_spawns: Vec<PageSpawn>,
    per_category_limit: usize,
) -> Result<ItemSourcesOutput> {
    let code = Wikicode::new(html);
    let templates = page_templates(&code)?;
    let limit = clamp_limit(per_category_limit);
    let mut names = vec![page.title.clone()];
    names.extend(
        templates
            .iter()
            .filter(|template| template.name == "infobox item")
            .filter_map(|infobox| infobox.text("name")),
    );
    let drops = SourceCategory::first(drop_rows(&code), limit);
    let shops = SourceCategory::first(shop_rows(&code), limit);
    let recipes = SourceCategory::first(recipes(&templates, &names), limit);
    let ground_spawns = SourceCategory::first(ground_spawns, limit);
    let mut warnings = Vec::new();
    warnings.extend(drop_cap_warning(drops.total));
    if drops.truncated {
        warnings.push(format!(
            "Drops truncated at {limit} of {}; find_drop_sources with offset={limit} lists the rest.",
            drops.total
        ));
    }
    if shops.truncated {
        warnings.push(format!(
            "Shops truncated at {limit} of {}; find_shop with offset={limit} lists the rest.",
            shops.total
        ));
    }
    if recipes.truncated {
        warnings.push(format!(
            "Recipes truncated at {limit} of {}; raise perCategoryLimit to see more.",
            recipes.total
        ));
    }
    if ground_spawns.truncated {
        warnings.push(format!(
            "Ground spawns truncated at {limit} of {}; get_page_spawns lists them all.",
            ground_spawns.total
        ));
    }
    Ok(ItemSourcesOutput {
        item: page.title,
        url: page.url,
        per_category_limit: limit,
        drops,
        shops,
        recipes,
        ground_spawns,
        warnings,
        provenance: page.provenance,
    })
}

fn item_version(
    infobox: &TemplateCall,
    bonuses: Option<&TemplateCall>,
    slot: Option<usize>,
    label: Option<String>,
    title: &str,
) -> ItemVersion {
    let raw = |key: &str| infobox.versioned(key, slot);
    let text = |key: &str| infobox.versioned_text(key, slot);
    let flag = |key: &str| raw(key).and_then(yes_no);
    let value = raw("value").and_then(integer);
    let not_alchable =
        flag("alchable") == Some(false) || raw("highalch").and_then(yes_no) == Some(false);
    let alchemy = |explicit: &str, percent: i64| {
        raw(explicit).and_then(integer).or_else(|| {
            value
                .filter(|_| !not_alchable)
                .map(|value| value * percent / 100)
        })
    };
    let (quest_item, quest) = match text("quest") {
        None => (None, None),
        Some(quest) => match yes_no(&quest) {
            Some(flag) => (Some(flag), None),
            None => (Some(true), Some(quest)),
        },
    };
    ItemVersion {
        name: text("name").unwrap_or_else(|| title.to_string()),
        ids: ids(raw("id")),
        examine: text("examine"),
        members: flag("members"),
        tradeable: flag("tradeable"),
        equipable: flag("equipable"),
        stackable: flag("stackable"),
        noteable: flag("noteable"),
        exchange: flag("exchange"),
        quest_item,
        quest,
        options: comma_list(text("options")),
        value,
        high_alchemy: alchemy("highalch", 60),
        low_alchemy: alchemy("lowalch", 40),
        weight: raw("weight").and_then(number),
        release: text("release"),
        destroy: text("destroy"),
        bonuses: bonuses.map(|bonuses| item_bonuses(bonuses, slot, label.as_deref())),
        version: label,
    }
}

/// Bonuses for an item version: the `Infobox Bonuses` version with the same label, else
/// the same version number, else its shared parameters.
fn item_bonuses(template: &TemplateCall, slot: Option<usize>, label: Option<&str>) -> ItemBonuses {
    let versions = template.versions();
    let slot = label
        .and_then(|label| {
            versions
                .iter()
                .find(|(_, name)| name.eq_ignore_ascii_case(label))
                .map(|(known, _)| *known)
        })
        .or_else(|| slot.filter(|slot| versions.iter().any(|(known, _)| known == slot)));
    let int = |key: &str| template.versioned(key, slot).and_then(integer);
    let text = |key: &str| template.versioned_text(key, slot);
    ItemBonuses {
        attack_stab: int("astab"),
        attack_slash: int("aslash"),
        attack_crush: int("acrush"),
        attack_magic: int("amagic"),
        attack_ranged: int("arange"),
        defence_stab: int("dstab"),
        defence_slash: int("dslash"),
        defence_crush: int("dcrush"),
        defence_magic: int("dmagic"),
        defence_ranged: int("drange"),
        melee_strength: int("str"),
        ranged_strength: int("rstr"),
        magic_damage: template.versioned("mdmg", slot).and_then(number),
        prayer: int("prayer"),
        slot: text("slot"),
        attack_speed: int("speed"),
        attack_range: text("attackrange"),
        combat_style: text("combatstyle"),
    }
}

/// Text of the first non-empty paragraph in the lead section.
fn lead_paragraph(code: &Wikicode) -> Option<String> {
    code.select("section[data-mw-section-id=\"0\"] > p")
        .iter()
        .map(node_text)
        .find(|text| !text.is_empty())
}

fn drop_rows(code: &Wikicode) -> Vec<DropSource> {
    rendered_tables(code)
        .iter()
        .filter(|table| has_headers(table, &["source", "level", "quantity", "rarity"]))
        .flat_map(|table| table.rows.iter().filter_map(|cells| drop_row(table, cells)))
        .collect()
}

fn drop_row(table: &RenderedTable, cells: &[Wikinode]) -> Option<DropSource> {
    let cell = |header: &str| table.column(header).and_then(|index| cells.get(index));
    let source_cell = cell("source")?;
    let link = source_cell.select_first("a[rel~=\"mw:WikiLink\"]");
    let source = match &link {
        Some(link) => {
            let label = link
                .children()
                .filter(|child| !has_class(child, "beast-version"))
                .collect::<Vec<_>>();
            nodes_text(&label)
        }
        None => text_without_subscripts(source_cell),
    };
    if source.is_empty() {
        return None;
    }
    Some(DropSource {
        source,
        page: link.as_ref().and_then(|link| attribute(link, "title")),
        variant: source_cell
            .select_first(".beast-version")
            .map(|version| node_text(&version))
            .filter(|version| !version.is_empty()),
        members: source_cell
            .select_first("sub[title=\"Members-only\"]")
            .is_some(),
        level: cell("level").and_then(cell_value),
        quantity: cell("quantity").and_then(cell_value),
        rarity: cell("rarity").and_then(cell_value),
        rarity_percent: cell("rarity").and_then(drop_percent),
    })
}

fn shop_rows(code: &Wikicode) -> Vec<ShopSource> {
    rendered_tables(code)
        .iter()
        .filter(|table| has_headers(table, &["seller", "location"]))
        .flat_map(|table| table.rows.iter().filter_map(|cells| shop_row(table, cells)))
        .collect()
}

fn shop_row(table: &RenderedTable, cells: &[Wikinode]) -> Option<ShopSource> {
    let cell = |header: &str| table.column(header).and_then(|index| cells.get(index));
    let seller = cell("seller")?;
    let (page, shop) = match first_link(seller) {
        Some((title, text)) => (Some(title), text),
        None => (None, node_text(seller)),
    };
    if shop.is_empty() {
        return None;
    }
    Some(ShopSource {
        shop,
        page,
        location: cell("location").and_then(cell_value),
        stock: cell("number in stock").and_then(cell_value),
        restock: cell("restock time").and_then(cell_value),
        sell_price: cell("price sold at").and_then(cell_value),
        buy_price: cell("price bought at").and_then(cell_value),
        currency: cell("price sold at")
            .and_then(icon_label)
            .or_else(|| cell("price bought at").and_then(icon_label)),
        price_change_percent: cell("change per").and_then(cell_value),
        members: cell("members").and_then(|members| {
            let label = icon_label(members).unwrap_or_else(|| node_text(members));
            let lower = label.to_ascii_lowercase();
            if lower.starts_with("member") {
                Some(true)
            } else if lower.starts_with("free-to-play") || lower == "f2p" {
                Some(false)
            } else {
                yes_no(&label)
            }
        }),
    })
}

/// The label of the first linked icon in a cell (a link `title`, else an image `alt`).
fn icon_label(cell: &Wikinode) -> Option<String> {
    cell.select_first("a[title]")
        .and_then(|link| attribute(&link, "title"))
        .or_else(|| {
            cell.select_first("img[alt]")
                .and_then(|image| attribute(&image, "alt"))
        })
        .filter(|label| !label.is_empty())
}

/// `Recipe` templates that make the item (or name no output).
fn recipes(templates: &[TemplateCall], names: &[String]) -> Vec<Recipe> {
    templates
        .iter()
        .filter(|template| template.name == "recipe")
        .map(recipe)
        .filter(|recipe| {
            recipe.outputs.is_empty()
                || recipe.outputs.iter().any(|output| {
                    names
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&output.name))
                })
        })
        .collect()
}

/// Numbered `Recipe` parameters (`mat1`, `mat2`, …) run up to this many.
const RECIPE_SLOTS: usize = 30;

fn recipe(template: &TemplateCall) -> Recipe {
    let amounts = |prefix: &str| {
        (1..=RECIPE_SLOTS)
            .filter_map(|index| {
                let name = template.text(&format!("{prefix}{index}"))?;
                Some(RecipeAmount {
                    name,
                    quantity: template
                        .text(&format!("{prefix}{index}quantity"))
                        .unwrap_or_else(|| "1".to_string()),
                })
            })
            .collect::<Vec<_>>()
    };
    let skills = (1..=RECIPE_SLOTS)
        .filter_map(|index| {
            let skill = template.text(&format!("skill{index}"))?;
            Some(RecipeSkill {
                skill,
                level: template
                    .raw(&format!("skill{index}lvl"))
                    .and_then(integer)
                    .and_then(|level| u32::try_from(level).ok()),
                experience: template.raw(&format!("skill{index}exp")).and_then(number),
                boostable: template
                    .raw(&format!("skill{index}boostable"))
                    .and_then(yes_no),
            })
        })
        .collect();
    Recipe {
        outputs: amounts("output"),
        materials: amounts("mat"),
        skills,
        tools: template.text("tools"),
        facilities: template.text("facilities"),
        ticks: template.text("ticks"),
        members: template.raw("members").and_then(yes_no),
        notes: template
            .raw("notes")
            .map(clean)
            .filter(|notes| !notes.is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{page, transclusion};
    use super::*;

    #[test]
    fn versioned_infobox_fields_override_shared_ones() {
        let html = format!(
            "<html><body><section data-mw-section-id=\"0\"><p>A <b>mask</b>.</p>{}{}</section></body></html>",
            transclusion(
                "Infobox Item",
                &[
                    ("version1", "Uncharged"),
                    ("version2", "Imbued"),
                    ("name", "Black mask"),
                    ("id1", "8921"),
                    ("id2", "11784, 11785"),
                    ("value", "1,000"),
                    ("value2", "2000"),
                    ("quest", "[[Cabin Fever]]"),
                    ("members", "Yes"),
                    ("options", "Wear, Drop"),
                ],
            ),
            transclusion(
                "Infobox Bonuses",
                &[
                    ("version1", "Uncharged"),
                    ("version2", "Imbued"),
                    ("dstab", "+10"),
                    ("dstab2", "+12"),
                    ("mdmg", "0"),
                    ("slot", "head"),
                ],
            ),
        );
        let output = item_info(page("Black mask"), &html).unwrap();
        assert_eq!(output.description.as_deref(), Some("A mask."));
        let [uncharged, imbued] = output.versions.as_slice() else {
            panic!("two versions expected");
        };
        assert_eq!(uncharged.version.as_deref(), Some("Uncharged"));
        assert_eq!(uncharged.ids, [8921]);
        assert_eq!(imbued.ids, [11784, 11785]);
        assert_eq!(
            (
                uncharged.value,
                uncharged.high_alchemy,
                uncharged.low_alchemy
            ),
            (Some(1000), Some(600), Some(400))
        );
        assert_eq!(imbued.value, Some(2000));
        assert_eq!(
            (imbued.quest_item, imbued.quest.as_deref()),
            (Some(true), Some("Cabin Fever"))
        );
        assert_eq!(uncharged.options, ["Wear", "Drop"]);
        let defence = |version: &ItemVersion| version.bonuses.as_ref().unwrap().defence_stab;
        assert_eq!((defence(uncharged), defence(imbued)), (Some(10), Some(12)));
    }

    #[test]
    fn unalchable_items_have_no_alchemy_prices() {
        let html = format!(
            "<html><body>{}</body></html>",
            transclusion(
                "Infobox Item",
                &[("value", "500"), ("alchable", "No"), ("quest", "No")],
            ),
        );
        let output = item_info(page("Token"), &html).unwrap();
        let version = &output.versions[0];
        assert_eq!(
            (version.value, version.high_alchemy, version.low_alchemy),
            (Some(500), None, None)
        );
        assert_eq!(
            (version.quest_item, version.version.as_deref()),
            (Some(false), None)
        );
    }

    const DROPS: &str = r#"<html><body><table class="wikitable item-drops"><tbody>
<tr><th>Source</th><th>Level</th><th>Quantity</th><th>Rarity</th><th>League region</th></tr>
<tr><td><a href="./Goblin#Drop_table_2" rel="mw:WikiLink" title="Goblin">Goblin <span class="beast-version">Drop table 2</span></a> <sub title="Members-only">(m)</sub></td><td data-sort-value="2">2; 5; 13 <span class="drops-combat"><img alt="Multicombat"/></span></td><td>1</td><td><span data-drop-fraction="1/744.7" data-drop-percent="0.134">1/744.7</span></td><td></td></tr>
<tr><td><a href="./Thug" rel="mw:WikiLink" title="Thug">Thug</a></td><td>10</td><td>1</td><td><span>Always</span></td><td></td></tr>
</tbody></table></body></html>"#;

    #[test]
    fn drop_source_rows_separate_variant_members_and_rarity() {
        let output = drop_sources(page("Grimy ranarr weed"), DROPS, 1, 0).unwrap();
        assert_eq!((output.total, output.next_offset), (2, Some(1)));
        let goblin = &output.sources[0];
        assert_eq!(goblin.source, "Goblin");
        assert_eq!(goblin.page.as_deref(), Some("Goblin"));
        assert_eq!(goblin.variant.as_deref(), Some("Drop table 2"));
        assert!(goblin.members);
        assert_eq!(goblin.level.as_deref(), Some("2; 5; 13"));
        assert_eq!(goblin.rarity.as_deref(), Some("1/744.7"));
        assert_eq!(goblin.rarity_percent, Some(0.134));
        let rest = drop_sources(page("Grimy ranarr weed"), DROPS, 5, 1).unwrap();
        assert_eq!(rest.sources[0].source, "Thug");
        assert!(!rest.sources[0].members && rest.sources[0].rarity_percent.is_none());
        assert!(
            drop_sources(page("Grimy ranarr weed"), DROPS, 5, 9)
                .unwrap()
                .sources
                .is_empty()
        );
    }

    #[test]
    fn shop_rows_read_prices_currency_and_membership() {
        let html = r#"<html><body><table class="wikitable store-locations-list"><tbody>
<tr><th>Seller</th><th>Location</th><th>Number in stock</th><th>Restock time</th><th>Price sold at</th><th>Price bought at</th><th>Change Per</th><th>Members</th><th>League region</th></tr>
<tr><td><a href="./Oziach_(shop)" rel="mw:WikiLink" title="Oziach (shop)">Oziach (shop)</a></td><td><a rel="mw:WikiLink" title="Edgeville">Edgeville</a></td><td>2</td><td>5m </td><td><span><a href="./Coins" title="Coins"><img alt="Coins"/></a></span> 84,500</td><td><span><a href="./Coins" title="Coins"><img/></a></span> 26,000</td><td>3.0%</td><td><span><a href="./Free-to-play" title="Free-to-play"><img alt="Free-to-play"/></a></span></td><td></td></tr>
</tbody></table></body></html>"#;
        let output = shops(page("Rune platebody"), html, 50, 0).unwrap();
        let shop = &output.shops[0];
        assert_eq!(
            (
                shop.shop.as_str(),
                shop.page.as_deref(),
                shop.location.as_deref()
            ),
            ("Oziach (shop)", Some("Oziach (shop)"), Some("Edgeville"))
        );
        assert_eq!(
            (
                shop.sell_price.as_deref(),
                shop.buy_price.as_deref(),
                shop.currency.as_deref()
            ),
            (Some("84,500"), Some("26,000"), Some("Coins"))
        );
        assert_eq!(
            (shop.stock.as_deref(), shop.restock.as_deref(), shop.members),
            (Some("2"), Some("5m"), Some(false))
        );
    }
}
