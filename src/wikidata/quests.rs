//! Quest requirements from a quest page's `Quest details` template, following
//! osrs-wiki-mcp's `get_quest_requirements` without judging any player's progress.

use anyhow::{Result, bail};
use parsoid::Wikicode;
use schemars::JsonSchema;
use serde::Serialize;

use crate::index::Provenance;
use crate::wikitext::{
    WikiPage, clean, inline_templates, integer, page_templates, sole_link_target, yes_no,
};

/// A skill level a quest requires.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SkillRequirement {
    pub skill: String,
    pub level: u32,
    /// `false` when the Wiki marks the level not boostable, `true` when boostable;
    /// absent when unstated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boostable: Option<bool>,
    /// The quest cannot be started without this level.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required_to_start: bool,
}

/// A quest to complete first.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PrerequisiteQuest {
    pub quest: String,
    /// 1 for a direct prerequisite, 2 for a prerequisite of that quest, and so on.
    pub depth: usize,
}

/// A quest's requirements as the Wiki's `Quest details` lists them.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuestRequirementsOutput {
    pub quest: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<String>,
    /// Where and how the quest starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<bool>,
    pub skills: Vec<SkillRequirement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quest_points: Option<u32>,
    /// Quests to complete first in the Wiki's order; `depth` rebuilds the tree.
    pub prerequisite_quests: Vec<PrerequisiteQuest>,
    /// Required items, one per line of the Wiki's list.
    pub items: Vec<String>,
    pub recommended: Vec<String>,
    pub enemies_to_defeat: Vec<String>,
    /// Requirement lines that are not one skill level or quest, such as miniquest
    /// progress, alternatives, or nested conditions of a prerequisite quest.
    pub manual_conditions: Vec<String>,
    pub warnings: Vec<String>,
    pub provenance: Provenance,
}

/// Requirements from the `Quest details` template on a quest page.
pub(crate) fn quest_requirements(page: WikiPage, html: &str) -> Result<QuestRequirementsOutput> {
    let templates = page_templates(&Wikicode::new(html))?;
    let Some(details) = templates
        .iter()
        .find(|template| template.name == "quest details")
    else {
        bail!(
            "{} has no Quest details template; use search_wiki to find the quest page",
            page.title
        );
    };
    let members = templates
        .iter()
        .find(|template| template.name == "infobox quest")
        .and_then(|infobox| infobox.raw("members"))
        .or_else(|| details.raw("members"))
        .and_then(yes_no);
    let mut requirements = Requirements::default();
    if let Some(wikitext) = details.raw("requirements") {
        requirements.read(wikitext);
    }
    let mut warnings = Vec::new();
    if details.raw("requirements").is_none() {
        warnings.push("The Quest details template lists no requirements.".to_string());
    }
    Ok(QuestRequirementsOutput {
        quest: page.title,
        url: page.url,
        description: details.text("description"),
        difficulty: details.text("difficulty"),
        length: details.text("length"),
        start: details.text("start"),
        members,
        skills: requirements.skills,
        quest_points: requirements.quest_points,
        prerequisite_quests: requirements.prerequisites,
        items: list(details.raw("items")),
        recommended: list(details.raw("recommended")),
        enemies_to_defeat: list(details.raw("kills")),
        manual_conditions: requirements.manual,
        warnings,
        provenance: page.provenance,
    })
}

#[derive(Default)]
struct Requirements {
    skills: Vec<SkillRequirement>,
    quest_points: Option<u32>,
    prerequisites: Vec<PrerequisiteQuest>,
    manual: Vec<String>,
}

impl Requirements {
    fn read(&mut self, wikitext: &str) {
        // Depth of the open "Completion of the following quests:" line, if any.
        let mut block: Option<usize> = None;
        for line in wikitext.lines() {
            let (depth, body) = marker(line);
            if body.is_empty() {
                continue;
            }
            if let Some(block_depth) = block {
                if depth > block_depth {
                    match sole_link_target(body) {
                        Some(quest) => self.prerequisites.push(PrerequisiteQuest {
                            quest,
                            depth: depth - block_depth,
                        }),
                        None => self.condition(body),
                    }
                    continue;
                }
                block = None;
            }
            let text = clean(body);
            if text
                .to_lowercase()
                .starts_with("completion of the following")
            {
                block = Some(depth);
                continue;
            }
            let levels = skill_levels(body);
            match levels.as_slice() {
                [(skill, level)] if !text.to_lowercase().contains(" or ") => {
                    if skill.eq_ignore_ascii_case("quest")
                        || skill.eq_ignore_ascii_case("quest points")
                    {
                        self.points(*level);
                    } else if !self.skills.iter().any(|known| {
                        known.skill.eq_ignore_ascii_case(skill) && known.level == *level
                    }) {
                        self.skills.push(SkillRequirement {
                            skill: skill.clone(),
                            level: *level,
                            boostable: flag(body, "boostable"),
                            required_to_start: flag(body, "questreqstart") == Some(true),
                        });
                    }
                }
                [] => match quest_points_text(&text) {
                    Some(points) => self.points(points),
                    None => self.condition(body),
                },
                _ => self.condition(body),
            }
        }
    }

    fn points(&mut self, points: u32) {
        self.quest_points = Some(self.quest_points.map_or(points, |known| known.max(points)));
    }

    fn condition(&mut self, body: &str) {
        let text = clean(body);
        if !text.is_empty()
            && !self
                .manual
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&text))
        {
            self.manual.push(text);
        }
    }
}

/// A wikitext list line's marker depth (`*`, `#`, `:`, `;`) and trimmed body.
fn marker(line: &str) -> (usize, &str) {
    let trimmed = line.trim_start();
    let depth = trimmed
        .bytes()
        .take_while(|byte| matches!(byte, b'*' | b'#' | b':' | b';'))
        .count();
    (depth, trimmed[depth..].trim())
}

/// `(skill, level)` of every `{{SCP|Skill|Level}}` call on a line.
fn skill_levels(body: &str) -> Vec<(String, u32)> {
    inline_templates(body)
        .into_iter()
        .filter(|call| call.name == "scp")
        .filter_map(|call| {
            let skill = clean(call.positional.first()?);
            let level = u32::try_from(integer(call.positional.get(1)?)?).ok()?;
            (!skill.is_empty() && level > 0).then_some((skill, level))
        })
        .collect()
}

/// The yes/no argument of a flag template such as `{{Boostable|no}}`.
fn flag(body: &str, name: &str) -> Option<bool> {
    inline_templates(body)
        .into_iter()
        .find(|call| call.name == name)
        .and_then(|call| call.positional.first().and_then(|value| yes_no(value)))
}

/// `N` from a plain-text `N Quest points` line.
fn quest_points_text(text: &str) -> Option<u32> {
    let lower = text.to_lowercase();
    let before = &lower[..lower.find("quest point")?];
    let digits = before
        .trim_end()
        .rsplit(|character: char| !(character.is_ascii_digit() || character == ','))
        .next()?
        .replace(',', "");
    digits.parse().ok()
}

/// One cleaned entry per list line, skipping blanks and "None", case-insensitively unique.
fn list(wikitext: Option<&str>) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    for line in wikitext.into_iter().flat_map(str::lines) {
        let text = clean(marker(line).1);
        if text.is_empty()
            || text.eq_ignore_ascii_case("none")
            || entries
                .iter()
                .any(|known| known.eq_ignore_ascii_case(&text))
        {
            continue;
        }
        entries.push(text);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{page, transclusion};
    use super::*;

    #[test]
    fn requirement_lines_split_into_skills_points_prerequisites_and_conditions() {
        let requirements = "*{{SCP|Quest|200|link=yes}} {{Questreqstart|yes}}\n\
             *{{SCP|Magic|75|link=yes}} {{Boostable|no}} {{Questreqstart|yes}}\n\
             *{{SCP|Agility|60|link=yes}} (higher recommended)\n\
             *{{SCP|Crafting|10}} or {{SCP|Fletching|10}}\n\
             *Completion of the following quests:\n\
             **[[Legends' Quest]]\n\
             ***[[Family Crest]]\n\
             **[[Bone Voyage]]\n\
             ***100 [[Kudos]]\n\
             *Started the [[Barbarian_Training#Pyre_ships|pyre ship]] portion";
        let html = format!(
            "<html><body>{}{}</body></html>",
            transclusion(
                "Quest details",
                &[
                    ("requirements", requirements),
                    ("items", "* [[Egg]]\n** A [[bucket]]\n* None"),
                    ("difficulty", "Grandmaster"),
                ],
            ),
            transclusion("Infobox Quest", &[("members", "Yes")]),
        );
        let output = quest_requirements(page("Dragon Slayer II"), &html).unwrap();
        assert_eq!(output.quest_points, Some(200));
        let skills = output
            .skills
            .iter()
            .map(|skill| {
                (
                    skill.skill.as_str(),
                    skill.level,
                    skill.boostable,
                    skill.required_to_start,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            skills,
            [
                ("Magic", 75, Some(false), true),
                ("Agility", 60, None, false)
            ]
        );
        let prerequisites = output
            .prerequisite_quests
            .iter()
            .map(|quest| (quest.quest.as_str(), quest.depth))
            .collect::<Vec<_>>();
        assert_eq!(
            prerequisites,
            [
                ("Legends' Quest", 1),
                ("Family Crest", 2),
                ("Bone Voyage", 1)
            ]
        );
        assert_eq!(
            output.manual_conditions,
            [
                "10 Crafting or 10 Fletching",
                "100 Kudos",
                "Started the pyre ship portion"
            ]
        );
        assert_eq!(output.items, ["Egg", "A bucket"]);
        assert_eq!(output.members, Some(true));
        assert_eq!(output.difficulty.as_deref(), Some("Grandmaster"));
    }

    #[test]
    fn pages_without_quest_details_are_rejected() {
        let html = format!(
            "<html><body>{}</body></html>",
            transclusion("Infobox Item", &[("name", "Egg")])
        );
        assert!(quest_requirements(page("Egg"), &html).is_err());
    }
}
