//! Monster facts from `Infobox Monster`, one entry per variant, plus the page's spawn
//! points and the drop tables the Wiki rendered on it.

use anyhow::{Result, bail};
use parsoid::{Wikicode, node::Wikinode};
use schemars::JsonSchema;
use serde::Serialize;

use super::{
    capped, cell_value, comma_list, drop_percent, ids, infobox_slots, not_applicable,
    text_without_subscripts,
};
use crate::extract::compact_space;
use crate::index::Provenance;
use crate::spawns::PageSpawn;
use crate::wikitext::{
    RenderedTable, TemplateCall, WikiPage, clean, first_link, integer, node_templates, number,
    page_templates, rendered_tables, section_path, yes_no,
};

/// Combat skill levels.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterLevels {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defence: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magic: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged: Option<i64>,
}

/// Aggressive (offensive) bonuses.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterOffence {
    /// Melee accuracy bonus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_bonus: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strength_bonus: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magic_attack: Option<i64>,
    /// Magic damage bonus in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magic_damage: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged_attack: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged_strength: Option<i64>,
}

/// Defensive bonuses.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterDefence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stab: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slash: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crush: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magic: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged_light: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged_standard: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranged_heavy: Option<i64>,
    /// Flat damage reduction per hit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flat_armour: Option<i64>,
}

/// Resistances and immunities as the Wiki states them.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterImmunities {
    /// Poison resistance; `100` means immune.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poison_resistance: Option<String>,
    /// Venom resistance; `100` means immune, `Poison` means venom only poisons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub venom_resistance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freeze_resistance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burn: Option<String>,
    /// Immune to the dwarf multicannon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cannon: Option<bool>,
    /// Immune to thralls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thrall: Option<bool>,
}

/// An elemental weakness to magic.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ElementalWeakness {
    pub element: String,
    /// Extra damage or accuracy in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<i64>,
}

/// Slayer facts.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SlayerInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experience: Option<f64>,
    /// Slayer task category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Slayer masters who assign it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assigned_by: Vec<String>,
}

/// One `Infobox Monster` variant with every field resolved for it; variants are never
/// combined.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterVariant {
    /// Variant label; absent on unversioned infoboxes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub name: String,
    /// Game NPC ids.
    pub ids: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub combat_level: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hitpoints: Option<i64>,
    /// Max hit as the Wiki writes it, possibly per attack style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_hit: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attack_styles: Vec<String>,
    /// Attack speed in game ticks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attack_speed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggressive: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poisonous: Option<String>,
    /// Size in tiles per side.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    /// Respawn time in game ticks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub respawn: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub examine: Option<String>,
    /// Monster attributes, such as `demon` or `undead`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<String>,
    /// Combat experience bonus in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xp_bonus: Option<f64>,
    pub levels: MonsterLevels,
    pub offence: MonsterOffence,
    pub defence: MonsterDefence,
    pub immunities: MonsterImmunities,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elemental_weakness: Option<ElementalWeakness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slayer: Option<SlayerInfo>,
    /// The drop-table version this variant uses (see `drops[].dropVersion`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drop_version: Option<String>,
}

/// One row of a monster's rendered drop tables.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterDrop {
    /// Headings above the drop table, outermost first, joined by ` > `, such as
    /// `Drops > Standard and Catacombs of Kourend > 100%`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Which variant's drop table this is, when the page has several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drop_version: Option<String>,
    pub item: String,
    /// Wiki page of the item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rarity: Option<String>,
    /// Drop chance per kill in percent (expected drops for multi-roll rarities).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rarity_percent: Option<f64>,
}

/// Separate variants of a monster with its spawn points and drops.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MonsterInfoOutput {
    pub monster: String,
    pub url: String,
    /// The requested variant, when one was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_variant: Option<String>,
    pub variants: Vec<MonsterVariant>,
    /// Spawn rows stored for the page.
    pub map_points: Vec<PageSpawn>,
    /// Rendered drop-table rows; with a selected variant, only its drop version.
    pub drops: Vec<MonsterDrop>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// Every `Infobox Monster` variant on a page, including those in `{{Switch infobox}}`
/// tabs (or the one named `variant`).
pub(crate) fn monster_info(
    page: WikiPage,
    html: &str,
    map_points: Vec<PageSpawn>,
    variant: Option<&str>,
) -> Result<MonsterInfoOutput> {
    let code = Wikicode::new(html);
    let templates = page_templates(&code)?;
    let infoboxes = templates
        .iter()
        .filter(|template| template.name == "infobox monster")
        .collect::<Vec<_>>();
    if infoboxes.is_empty() {
        if templates
            .iter()
            .any(|template| template.name == "infobox npc")
        {
            bail!(
                "{} is a non-combat NPC: its page has an Infobox NPC but no Infobox Monster, so there are no combat stats. Use get_page_spawns for its locations and npc ids, or get_wiki_page for the page.",
                page.title
            );
        }
        bail!(
            "{} has no Infobox Monster; use search_wiki to find the monster page",
            page.title
        );
    }
    let slots = infobox_slots(&infoboxes);
    let wanted = variant
        .map(|variant| compact_space(&variant.replace('_', " ")))
        .filter(|variant| !variant.is_empty());
    let mut warnings = Vec::new();
    let slots = match &wanted {
        None => capped(slots, &mut warnings),
        Some(wanted) => {
            let labels = slots
                .iter()
                .filter_map(|(_, _, label)| label.as_deref())
                .collect::<Vec<_>>();
            if labels.is_empty() {
                bail!("{} has no variants; omit variant", page.title);
            }
            match slots.iter().find(|(_, _, label)| {
                label
                    .as_deref()
                    .is_some_and(|label| label.eq_ignore_ascii_case(wanted))
            }) {
                Some(found) => vec![found.clone()],
                None => bail!(
                    "{} has no variant {wanted}; its variants are: {}",
                    page.title,
                    labels.join(", ")
                ),
            }
        }
    };
    let variants = slots
        .into_iter()
        .map(|(infobox, slot, label)| monster_variant(infobox, slot, label, &page.title))
        .collect::<Vec<_>>();
    let mut drops = monster_drops(&code);
    let selected_variant = wanted.and(variants.first().and_then(|only| only.version.clone()));
    if let Some(selected) = variants.first().filter(|_| selected_variant.is_some()) {
        let wanted = selected.drop_version.as_ref().or(selected.version.as_ref());
        let labelled = |drop: &MonsterDrop| {
            drop.drop_version.as_ref().is_some_and(|table| {
                wanted.is_some_and(|wanted| table.eq_ignore_ascii_case(wanted))
            })
        };
        if drops.iter().any(labelled) {
            // An unlabelled table under another variant's drop-table heading is theirs.
            let mut others = drops
                .iter()
                .filter(|drop| !labelled(drop))
                .filter_map(|drop| drop.drop_version.clone())
                .collect::<Vec<_>>();
            others.sort_unstable();
            others.dedup();
            let under_other = |drop: &MonsterDrop| {
                drop.section.as_ref().is_some_and(|section| {
                    section.split(" > ").any(|heading| {
                        others
                            .iter()
                            .any(|other| other.eq_ignore_ascii_case(heading))
                    })
                })
            };
            drops.retain(|drop| {
                labelled(drop) || (drop.drop_version.is_none() && !under_other(drop))
            });
        } else if drops.iter().any(|drop| drop.drop_version.is_some()) {
            warnings.push(format!(
                "No drop table is labelled {}; every drop table is listed, so check each drop's section.",
                wanted.map_or("for this variant", String::as_str)
            ));
        }
    }
    Ok(MonsterInfoOutput {
        monster: page.title,
        url: page.url,
        selected_variant,
        variants,
        map_points,
        drops,
        warnings,
        provenance: page.provenance,
    })
}

fn monster_variant(
    infobox: &TemplateCall,
    slot: Option<usize>,
    label: Option<String>,
    title: &str,
) -> MonsterVariant {
    let raw = |key: &str| infobox.versioned(key, slot);
    let text = |key: &str| {
        infobox
            .versioned_text(key, slot)
            .filter(|text| !not_applicable(text))
    };
    let int = |key: &str| raw(key).and_then(integer);
    let immune = |key: &str| {
        raw(key).and_then(|value| {
            let lower = clean(value).to_ascii_lowercase();
            if lower.starts_with("not immune") {
                Some(false)
            } else if lower.starts_with("immune") {
                Some(true)
            } else {
                yes_no(value)
            }
        })
    };
    let slayer = SlayerInfo {
        level: int("slaylvl"),
        experience: raw("slayxp").and_then(number),
        category: text("cat"),
        assigned_by: comma_list(text("assignedby")),
    };
    let has_slayer = slayer.level.is_some()
        || slayer.experience.is_some()
        || slayer.category.is_some()
        || !slayer.assigned_by.is_empty();
    MonsterVariant {
        name: text("name").unwrap_or_else(|| title.to_string()),
        ids: ids(raw("id")),
        members: raw("members").and_then(yes_no),
        combat_level: int("combat"),
        hitpoints: int("hitpoints"),
        max_hit: text("max hit"),
        attack_styles: comma_list(text("attack style"))
            .into_iter()
            .filter(|style| !style.eq_ignore_ascii_case("none"))
            .collect(),
        attack_speed: int("attack speed"),
        aggressive: text("aggressive"),
        poisonous: text("poisonous"),
        size: int("size"),
        respawn: int("respawn"),
        examine: text("examine"),
        attributes: comma_list(text("attributes")),
        xp_bonus: raw("xpbonus").and_then(number),
        levels: MonsterLevels {
            attack: int("att"),
            strength: int("str"),
            defence: int("def"),
            magic: int("mage"),
            ranged: int("range"),
        },
        offence: MonsterOffence {
            attack_bonus: int("attbns"),
            strength_bonus: int("strbns"),
            magic_attack: int("amagic"),
            magic_damage: int("mbns"),
            ranged_attack: int("arange"),
            ranged_strength: int("rngbns"),
        },
        defence: MonsterDefence {
            stab: int("dstab"),
            slash: int("dslash"),
            crush: int("dcrush"),
            magic: int("dmagic"),
            ranged_light: int("dlight"),
            ranged_standard: int("dstandard"),
            ranged_heavy: int("dheavy"),
            flat_armour: int("flatarmour"),
        },
        immunities: MonsterImmunities {
            poison_resistance: text("poisonresistance"),
            venom_resistance: text("venomresistance"),
            freeze_resistance: text("freezeresistance"),
            burn: text("immuneburn"),
            cannon: immune("immunecannon"),
            thrall: immune("immunethrall"),
        },
        elemental_weakness: text("elementalweaknesstype")
            .filter(|element| !element.eq_ignore_ascii_case("none"))
            .map(|element| ElementalWeakness {
                element,
                percent: int("elementalweaknesspercent"),
            }),
        slayer: has_slayer.then_some(slayer),
        drop_version: text("dropversion"),
        version: label,
    }
}

/// Rows of the rendered item drop tables (headers `Item`, `Quantity`, `Rarity`, …).
fn monster_drops(code: &Wikicode) -> Vec<MonsterDrop> {
    rendered_tables(code)
        .iter()
        .filter(|table| {
            ["item", "quantity", "rarity"]
                .iter()
                .all(|header| table.column(header).is_some())
        })
        .flat_map(|table| {
            let path = section_path(&table.node);
            let section = (!path.is_empty()).then(|| path.join(" > "));
            let drop_version = node_templates(&table.node)
                .iter()
                .find(|template| template.name == "dropstablehead")
                .and_then(|head| head.text("dropversion"));
            table.rows.iter().filter_map(move |cells| {
                drop_row(table, cells, section.clone(), drop_version.clone())
            })
        })
        .collect()
}

fn drop_row(
    table: &RenderedTable,
    cells: &[Wikinode],
    section: Option<String>,
    drop_version: Option<String>,
) -> Option<MonsterDrop> {
    let cell = |header: &str| table.column(header).and_then(|index| cells.get(index));
    let item_cell = cell("item")?;
    let item = text_without_subscripts(item_cell);
    if item.is_empty() {
        return None;
    }
    Some(MonsterDrop {
        section,
        drop_version,
        page: first_link(item_cell).map(|(title, _)| title),
        item,
        quantity: cell("quantity").and_then(cell_value),
        rarity: cell("rarity").and_then(cell_value),
        rarity_percent: cell("rarity").and_then(drop_percent),
    })
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{page, transclusion};
    use super::*;

    fn drop_table(version: Option<&str>, item: &str, rarity: &str) -> String {
        let head = version.map_or(String::new(), |version| {
            format!(
                r#" typeof="mw:Transclusion" data-mw='{{"parts":[{{"template":{{"target":{{"wt":"DropsTableHead"}},"params":{{"dropversion":{{"wt":"{version}"}}}}}}}}]}}'"#
            )
        });
        format!(
            r#"<table class="wikitable item-drops"{head}><tbody>
<tr><th></th><th>Item</th><th>Quantity</th><th>Rarity</th><th>Price</th><th>High Alch</th></tr>
<tr><td></td><td><a rel="mw:WikiLink" title="{item}">{item}</a></td><td>1</td><td>{rarity}</td><td>N/A</td><td></td></tr>
</tbody></table>"#
        )
    }

    fn abyssal_demon() -> String {
        let infobox = transclusion(
            "Infobox Monster",
            &[
                ("version1", "Standard"),
                ("version2", "Catacombs of Kourend"),
                ("version3", "Wilderness Slayer Cave"),
                ("name", "Abyssal demon"),
                ("id1", "415"),
                ("id2", "7241"),
                ("combat", "124"),
                ("hitpoints", "150"),
                ("hitpoints2", "N/A"),
                ("attack style", "[[Stab]]"),
                ("dstab", "20"),
                ("immunecannon", "Not immune"),
                (
                    "elementalweaknesstype",
                    "<!-- if no weakness, remove this parameter -->",
                ),
                ("assignedby", "vannaka,chaeldar, Mortimer"),
                ("dropversion1", "Standard"),
                ("dropversion2", "Catacombs"),
                ("dropversion3", "Wilderness Slayer Cave"),
            ],
        );
        format!(
            r#"<html><body><section data-mw-section-id="0">{infobox}</section>
<section data-mw-section-id="1"><h2>Drops</h2><section data-mw-section-id="2"><h3>100%</h3>{}{}{}</section><section data-mw-section-id="3"><h3>Standard</h3>{}</section></section></body></html>"#,
            drop_table(Some("Standard"), "Black sword", "4/128"),
            drop_table(
                Some("Catacombs"),
                "Ancient shard",
                r#"<span data-drop-percent="0.4">1/250</span>"#
            ),
            drop_table(None, "Abyssal ashes", "Always"),
            drop_table(None, "Clue scroll (hard)", "1/1,200"),
        )
    }

    fn items(output: &MonsterInfoOutput) -> Vec<&str> {
        output.drops.iter().map(|drop| drop.item.as_str()).collect()
    }

    #[test]
    fn variants_resolve_their_own_fields_and_drop_tables() {
        let output =
            monster_info(page("Abyssal demon"), &abyssal_demon(), Vec::new(), None).unwrap();
        let [standard, catacombs, _] = output.variants.as_slice() else {
            panic!("three variants expected");
        };
        assert_eq!(
            (standard.ids.as_slice(), catacombs.ids.as_slice()),
            ([415].as_slice(), [7241].as_slice())
        );
        assert_eq!((standard.hitpoints, catacombs.hitpoints), (Some(150), None));
        assert_eq!(standard.attack_styles, ["Stab"]);
        assert_eq!(standard.immunities.cannon, Some(false));
        assert!(standard.elemental_weakness.is_none());
        assert_eq!(
            standard.slayer.as_ref().unwrap().assigned_by,
            ["vannaka", "chaeldar", "Mortimer"]
        );
        assert_eq!(
            items(&output),
            [
                "Black sword",
                "Ancient shard",
                "Abyssal ashes",
                "Clue scroll (hard)"
            ]
        );
        let shard = &output.drops[1];
        assert_eq!(
            (
                shard.section.as_deref(),
                shard.drop_version.as_deref(),
                shard.rarity_percent
            ),
            (Some("Drops > 100%"), Some("Catacombs"), Some(0.4))
        );
    }

    #[test]
    fn a_selected_variant_keeps_its_labelled_and_shared_drop_tables() {
        let catacombs = monster_info(
            page("Abyssal demon"),
            &abyssal_demon(),
            Vec::new(),
            Some("catacombs_of_kourend"),
        )
        .unwrap();
        assert_eq!(
            catacombs.selected_variant.as_deref(),
            Some("Catacombs of Kourend")
        );
        assert_eq!(catacombs.variants.len(), 1);
        assert_eq!(items(&catacombs), ["Ancient shard", "Abyssal ashes"]);
        assert!(catacombs.warnings.is_empty());

        let wilderness = monster_info(
            page("Abyssal demon"),
            &abyssal_demon(),
            Vec::new(),
            Some("Wilderness Slayer Cave"),
        )
        .unwrap();
        assert_eq!(
            items(&wilderness).len(),
            4,
            "no labelled table: keep every table"
        );
        assert_eq!(wilderness.warnings.len(), 1);

        assert!(
            monster_info(
                page("Abyssal demon"),
                &abyssal_demon(),
                Vec::new(),
                Some("Wilderness")
            )
            .is_err()
        );
    }

    #[test]
    fn switch_infobox_tabs_are_variants_named_by_their_tabs() {
        let switch = transclusion(
            "Switch infobox",
            &[
                ("text1", "Form 1"),
                (
                    "item1",
                    "{{Infobox Monster\n|name = Koschei\n|id = 4290\n|hitpoints = 30\n}}",
                ),
                ("text2", "Form 2"),
                (
                    "item2",
                    "{{Infobox Monster|name=Koschei|id=4291|hitpoints=50}}",
                ),
            ],
        );
        let html = format!(
            "<html><body><section data-mw-section-id=\"0\">{switch}</section></body></html>"
        );

        let output = monster_info(page("Koschei the deathless"), &html, Vec::new(), None).unwrap();
        assert_eq!(
            output
                .variants
                .iter()
                .map(|variant| (
                    variant.version.as_deref(),
                    variant.ids.as_slice(),
                    variant.hitpoints
                ))
                .collect::<Vec<_>>(),
            [
                (Some("Form 1"), [4290].as_slice(), Some(30)),
                (Some("Form 2"), [4291].as_slice(), Some(50)),
            ]
        );
        let selected = monster_info(
            page("Koschei the deathless"),
            &html,
            Vec::new(),
            Some("form 2"),
        )
        .unwrap();
        assert_eq!(selected.selected_variant.as_deref(), Some("Form 2"));
        assert_eq!(selected.variants.len(), 1);

        let npc = format!(
            "<html><body>{}</body></html>",
            transclusion("Infobox NPC", &[("name", "Digsite workman")])
        );
        let error = monster_info(page("Digsite workman"), &npc, Vec::new(), None).unwrap_err();
        assert!(error.to_string().contains("get_page_spawns"));
    }
}
