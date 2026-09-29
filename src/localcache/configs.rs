//! Config definition decoders (JS5 index 2) for the current OSRS layouts,
//! following RuneLite's cache loaders. Each decoder renders the fields a
//! record sets, in decode order, and fails on an opcode it does not know
//! rather than guessing its width.

use std::fmt::Display;

use anyhow::{Result, bail};

use super::js5::Reader;

/// One decoded record: its display name (when it has one), a short summary,
/// and every field it sets.
#[derive(Debug, Default)]
pub(crate) struct Decoded {
    pub name: Option<String>,
    pub summary: String,
    pub fields: Fields,
}

/// Rendered `key=value` fields in decode order. Setting a key again replaces
/// it, since later opcodes override earlier ones (for example models via
/// opcode 1 and 61).
#[derive(Debug, Default)]
pub(crate) struct Fields(Vec<(String, String)>);

impl Fields {
    pub fn set(&mut self, key: impl Into<String>, value: impl Display) {
        let key = key.into();
        let value = value.to_string();
        match self.0.iter_mut().find(|(existing, _)| *existing == key) {
            Some(entry) => entry.1 = value,
            None => self.0.push((key, value)),
        }
    }

    /// Appends to a multi-valued field (conditional ops, subops, counts).
    pub fn add(&mut self, key: &str, value: impl Display) {
        match self.0.iter_mut().find(|(existing, _)| existing == key) {
            Some(entry) => {
                entry.1.push_str(" | ");
                entry.1.push_str(&value.to_string());
            }
            None => self.0.push((key.to_string(), value.to_string())),
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
    }

    /// Renames database `column<N>`/`default<N>` fields to the table's
    /// column names (`<name>` and `<name>.default`).
    pub fn name_columns(&mut self, columns: &[String]) {
        for (key, _) in &mut self.0 {
            let (prefix, suffix) = if let Some(index) = key.strip_prefix("column") {
                (index, "")
            } else if let Some(index) = key.strip_prefix("default") {
                (index, ".default")
            } else {
                continue;
            };
            if let Some(name) = prefix
                .parse::<usize>()
                .ok()
                .and_then(|index| columns.get(index))
                .filter(|name| !name.is_empty())
            {
                *key = format!("{name}{suffix}");
            }
        }
    }

    pub fn render(&self) -> String {
        self.0
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// A decoder for one config type.
pub(crate) type Decoder = fn(&[u8]) -> Result<Decoded>;

fn list<T: Display>(values: &[T]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn u16s(reader: &mut Reader<'_>, count: usize) -> Result<Vec<u16>> {
    (0..count).map(|_| reader.u16()).collect()
}

fn i32s(reader: &mut Reader<'_>, count: usize) -> Result<Vec<i32>> {
    (0..count).map(|_| reader.i32()).collect()
}

/// `count u8` then `find, replace` short pairs, rendered `[find->replace, ...]`.
fn replacements(reader: &mut Reader<'_>, signed: bool) -> Result<String> {
    let count = usize::from(reader.u8()?);
    let mut pairs = Vec::with_capacity(count);
    for _ in 0..count {
        let (find, replace) = if signed {
            (i32::from(reader.i16()?), i32::from(reader.i16()?))
        } else {
            (i32::from(reader.u16()?), i32::from(reader.u16()?))
        };
        pairs.push(format!("{find}->{replace}"));
    }
    Ok(list(&pairs))
}

/// Opcode 249: `count u8`, then per entry `is_string u8`, `id u24` and a
/// string, long (type 2), or int value. Rendered `{id=value, ...}`.
fn params(reader: &mut Reader<'_>) -> Result<String> {
    let count = reader.u8()?;
    let mut entries = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let kind = reader.u8()?;
        let id = reader.u24()?;
        let value = match kind {
            1 => reader.string()?,
            2 => reader.i64()?.to_string(),
            _ => reader.i32()?.to_string(),
        };
        entries.push(format!("{id}={value}"));
    }
    Ok(format!("{{{}}}", entries.join(", ")))
}

/// A transform list: varbit and varp (`0xFFFF` = none), `count u8`, then
/// `count + 1` ids, plus an explicit default when `with_default`.
fn transforms(fields: &mut Fields, reader: &mut Reader<'_>, with_default: bool) -> Result<()> {
    let varbit = reader.u16_or_none()?;
    let varp = reader.u16_or_none()?;
    let default = if with_default {
        reader.u16_or_none()?
    } else {
        -1
    };
    let count = usize::from(reader.u8()?);
    let mut ids = (0..=count)
        .map(|_| reader.u16_or_none())
        .collect::<Result<Vec<_>>>()?;
    ids.push(default);
    fields.set("transformVarbit", varbit);
    fields.set("transformVarp", varp);
    fields.set("transforms", list(&ids));
    Ok(())
}

/// Opcodes 30-34 style menu op; the client drops ops named "Hidden".
fn op(fields: &mut Fields, reader: &mut Reader<'_>, key: String) -> Result<()> {
    let text = reader.string()?;
    if !text.eq_ignore_ascii_case("Hidden") {
        fields.set(key, text);
    }
    Ok(())
}

fn sub_op(fields: &mut Fields, reader: &mut Reader<'_>) -> Result<()> {
    let index = reader.u8()?;
    let sub = reader.u8()?;
    let text = reader.string()?;
    fields.add("subOps", format!("op{}.{sub}={text}", u16::from(index) + 1));
    Ok(())
}

fn conditional_op(fields: &mut Fields, reader: &mut Reader<'_>) -> Result<()> {
    let index = reader.u8()?;
    let varp = reader.u16_or_none()?;
    let varbit = reader.u16_or_none()?;
    let min = reader.i32()?;
    let max = reader.i32()?;
    let text = reader.string()?;
    fields.add(
        "conditionalOps",
        format!(
            "op{}={text} (varp={varp}, varbit={varbit}, {min}..{max})",
            u16::from(index) + 1
        ),
    );
    Ok(())
}

fn conditional_sub_op(fields: &mut Fields, reader: &mut Reader<'_>) -> Result<()> {
    let index = reader.u8()?;
    let sub = reader.u16()?;
    let varp = reader.u16_or_none()?;
    let varbit = reader.u16_or_none()?;
    let min = reader.i32()?;
    let max = reader.i32()?;
    let text = reader.string()?;
    fields.add(
        "conditionalSubOps",
        format!(
            "op{}.{sub}={text} (varp={varp}, varbit={varbit}, {min}..{max})",
            u16::from(index) + 1
        ),
    );
    Ok(())
}

fn unknown(opcode: u8, reader: &Reader<'_>) -> anyhow::Error {
    anyhow::anyhow!(
        "unknown opcode {opcode} at offset {}",
        reader.position() - 1
    )
}

/// NPC types (config group 9).
pub(crate) fn npc(data: &[u8]) -> Result<Decoded> {
    const STATS: [&str; 6] = [
        "attack",
        "defence",
        "strength",
        "hitpoints",
        "ranged",
        "magic",
    ];
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    let (mut size, mut combat, mut hitpoints) = (1u8, -1i32, 1u16);
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => {
                let count = usize::from(reader.u8()?);
                fields.set("models", list(&u16s(&mut reader, count)?));
            }
            2 => {
                let name = reader.string()?;
                fields.set("name", &name);
                decoded.name = Some(name);
            }
            12 => {
                size = reader.u8()?;
                fields.set("size", size);
            }
            13 => fields.set("standAnim", reader.u16_or_none()?),
            14 => fields.set("walkAnim", reader.u16_or_none()?),
            15 => fields.set("turnLeftAnim", reader.u16_or_none()?),
            16 => fields.set("turnRightAnim", reader.u16_or_none()?),
            17 => {
                fields.set("walkAnim", reader.u16_or_none()?);
                fields.set("walkBackAnim", reader.u16_or_none()?);
                fields.set("walkLeftAnim", reader.u16_or_none()?);
                fields.set("walkRightAnim", reader.u16_or_none()?);
            }
            18 => fields.set("category", reader.u16()?),
            30..=34 => op(fields, &mut reader, format!("op{}", opcode - 29))?,
            40 => fields.set("recolours", replacements(&mut reader, false)?),
            41 => fields.set("retextures", replacements(&mut reader, false)?),
            60 => {
                let count = usize::from(reader.u8()?);
                fields.set("chatheadModels", list(&u16s(&mut reader, count)?));
            }
            61 => {
                let count = usize::from(reader.u8()?);
                fields.set("models", list(&i32s(&mut reader, count)?));
            }
            62 => {
                let count = usize::from(reader.u8()?);
                fields.set("chatheadModels", list(&i32s(&mut reader, count)?));
            }
            74..=79 => {
                let value = reader.u16()?;
                if opcode == 77 {
                    hitpoints = value;
                }
                fields.set(STATS[usize::from(opcode - 74)], value);
            }
            93 => fields.set("minimapVisible", false),
            95 => {
                combat = i32::from(reader.u16()?);
                fields.set("combatLevel", combat);
            }
            97 => fields.set("widthScale", reader.u16()?),
            98 => fields.set("heightScale", reader.u16()?),
            99 => fields.set("renderPriority", 1),
            100 => fields.set("ambient", reader.i8()?),
            101 => fields.set("contrast", reader.i8()?),
            102 => {
                let bits = reader.u8()?;
                let mut icons = Vec::new();
                for slot in 0..8 {
                    if bits & (1 << slot) != 0 {
                        let archive = reader.big_smart_or_none()?;
                        let sprite = reader.short_smart_minus_one()?;
                        icons.push(format!("{archive}:{sprite}"));
                    }
                }
                fields.set("headIcons", list(&icons));
            }
            103 => fields.set("rotationSpeed", reader.u16()?),
            106 => transforms(fields, &mut reader, false)?,
            107 => fields.set("interactable", false),
            109 => fields.set("rotationFlag", false),
            111 => fields.set("renderPriority", 2),
            114 => fields.set("runAnim", reader.u16_or_none()?),
            115 => {
                fields.set("runAnim", reader.u16_or_none()?);
                fields.set("runBackAnim", reader.u16_or_none()?);
                fields.set("runLeftAnim", reader.u16_or_none()?);
                fields.set("runRightAnim", reader.u16_or_none()?);
            }
            116 => fields.set("crawlAnim", reader.u16_or_none()?),
            117 => {
                fields.set("crawlAnim", reader.u16_or_none()?);
                fields.set("crawlBackAnim", reader.u16_or_none()?);
                fields.set("crawlLeftAnim", reader.u16_or_none()?);
                fields.set("crawlRightAnim", reader.u16_or_none()?);
            }
            118 => transforms(fields, &mut reader, true)?,
            122 => fields.set("follower", true),
            123 => fields.set("lowPriorityFollowerOps", true),
            124 => fields.set("height", reader.u16()?),
            126 => fields.set("footprintSize", reader.u16()?),
            129 => fields.set("unknown129", true),
            130 => fields.set("idleAnimRestart", true),
            145 => fields.set("canHideForOverlap", true),
            146 => fields.set("overlapTintHsl", reader.u16()?),
            147 => fields.set("zbuf", false),
            249 => fields.set("params", params(&mut reader)?),
            251 => sub_op(fields, &mut reader)?,
            252 => conditional_op(fields, &mut reader)?,
            253 => conditional_sub_op(fields, &mut reader)?,
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = format!("combat={combat}, size={size}, hp={hitpoints}");
    Ok(decoded)
}

/// Item types (config group 10).
pub(crate) fn obj(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    let (mut cost, mut stackable, mut members) = (1i32, false, false);
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => fields.set("inventoryModel", reader.u16()?),
            2 => {
                let name = reader.string()?;
                fields.set("name", &name);
                decoded.name = Some(name);
            }
            3 => fields.set("examine", reader.string()?),
            4 => fields.set("zoom2d", reader.u16()?),
            5 => fields.set("xan2d", reader.u16()?),
            6 => fields.set("yan2d", reader.u16()?),
            7 => fields.set("xOffset2d", reader.i16()?),
            8 => fields.set("yOffset2d", reader.i16()?),
            9 => fields.set("unknown9", reader.string()?),
            11 => {
                stackable = true;
                fields.set("stackable", 1);
            }
            12 => {
                cost = reader.i32()?;
                fields.set("cost", cost);
            }
            13 => fields.set("wearPos1", reader.i8()?),
            14 => fields.set("wearPos2", reader.i8()?),
            15 => fields.set("tradeable", false),
            16 => {
                members = true;
                fields.set("members", true);
            }
            23 => {
                fields.set("maleModel0", reader.u16()?);
                fields.set("maleOffset", reader.u8()?);
            }
            24 => fields.set("maleModel1", reader.u16()?),
            25 => {
                fields.set("femaleModel0", reader.u16()?);
                fields.set("femaleOffset", reader.u8()?);
            }
            26 => fields.set("femaleModel1", reader.u16()?),
            27 => fields.set("wearPos3", reader.i8()?),
            30..=34 => op(fields, &mut reader, format!("groundOp{}", opcode - 29))?,
            35..=39 => fields.set(format!("op{}", opcode - 34), reader.string()?),
            40 => fields.set("recolours", replacements(&mut reader, false)?),
            41 => fields.set("retextures", replacements(&mut reader, false)?),
            42 => fields.set("shiftClickDropIndex", reader.i8()?),
            43 => {
                let index = reader.u8()?;
                loop {
                    let sub = reader.u8()?;
                    if sub == 0 {
                        break;
                    }
                    let text = reader.string()?;
                    fields.add(
                        "subOps",
                        format!("op{}.{}={text}", u16::from(index) + 1, sub - 1),
                    );
                }
            }
            44 => fields.set("inventoryModel", reader.i32()?),
            45 => {
                fields.set("maleModel0", reader.i32()?);
                fields.set("maleOffset", reader.u8()?);
            }
            46 => fields.set("maleModel1", reader.i32()?),
            47 => fields.set("maleModel2", reader.i32()?),
            48 => {
                fields.set("femaleModel0", reader.i32()?);
                fields.set("femaleOffset", reader.u8()?);
            }
            49 => fields.set("femaleModel1", reader.i32()?),
            50 => fields.set("femaleModel2", reader.i32()?),
            51 => fields.set("maleHeadModel", reader.i32()?),
            52 => fields.set("maleHeadModel2", reader.i32()?),
            53 => fields.set("femaleHeadModel", reader.i32()?),
            54 => fields.set("femaleHeadModel2", reader.i32()?),
            65 => fields.set("geTradeable", true),
            75 => fields.set("weight", reader.i16()?),
            78 => fields.set("maleModel2", reader.u16()?),
            79 => fields.set("femaleModel2", reader.u16()?),
            90 => fields.set("maleHeadModel", reader.u16()?),
            91 => fields.set("femaleHeadModel", reader.u16()?),
            92 => fields.set("maleHeadModel2", reader.u16()?),
            93 => fields.set("femaleHeadModel2", reader.u16()?),
            94 => fields.set("category", reader.u16()?),
            95 => fields.set("zan2d", reader.u16()?),
            97 => fields.set("notedId", reader.u16()?),
            98 => fields.set("notedTemplate", reader.u16()?),
            100..=109 => {
                let item = reader.u16()?;
                let count = reader.u16()?;
                fields.add("countObjs", format!("{item}x{count}"));
            }
            110 => fields.set("resizeX", reader.u16()?),
            111 => fields.set("resizeY", reader.u16()?),
            112 => fields.set("resizeZ", reader.u16()?),
            113 => fields.set("ambient", reader.i8()?),
            114 => fields.set("contrast", reader.i8()?),
            115 => fields.set("team", reader.u8()?),
            139 => fields.set("boughtId", reader.u16()?),
            140 => fields.set("boughtTemplateId", reader.u16()?),
            148 => fields.set("placeholderId", reader.u16()?),
            149 => fields.set("placeholderTemplateId", reader.u16()?),
            160 => fields.set("stackable", 2),
            200 => sub_op(fields, &mut reader)?,
            201 => conditional_op(fields, &mut reader)?,
            202 => conditional_sub_op(fields, &mut reader)?,
            249 => fields.set("params", params(&mut reader)?),
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = format!("cost={cost}, stackable={stackable}, members={members}");
    Ok(decoded)
}

/// Loc (scenery) types (config group 6).
pub(crate) fn loc(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    let (mut width, mut length) = (1u8, 1u8);
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 | 6 => {
                let count = usize::from(reader.u8()?);
                let mut models = Vec::with_capacity(count);
                for _ in 0..count {
                    let model = if opcode == 1 {
                        i32::from(reader.u16()?)
                    } else {
                        reader.i32()?
                    };
                    models.push(format!("{model}:{}", reader.u8()?));
                }
                if count > 0 {
                    fields.set("models", list(&models));
                }
            }
            5 | 7 => {
                let count = usize::from(reader.u8()?);
                let models = if opcode == 5 {
                    u16s(&mut reader, count)?
                        .into_iter()
                        .map(i32::from)
                        .collect()
                } else {
                    i32s(&mut reader, count)?
                };
                if count > 0 {
                    fields.set("models", list(&models));
                }
            }
            2 => {
                let name = reader.string()?;
                fields.set("name", &name);
                decoded.name = Some(name);
            }
            14 => {
                width = reader.u8()?;
                fields.set("sizeX", width);
            }
            15 => {
                length = reader.u8()?;
                fields.set("sizeY", length);
            }
            17 => {
                fields.set("interactType", 0);
                fields.set("blocksProjectile", false);
            }
            18 => fields.set("blocksProjectile", false),
            19 => fields.set("wallOrDoor", reader.u8()?),
            21 => fields.set("contouredGround", 0),
            22 => fields.set("mergeNormals", true),
            23 => fields.set("modelClipped", true),
            24 => fields.set("animation", reader.u16_or_none()?),
            27 => fields.set("interactType", 1),
            28 => fields.set("decorDisplacement", reader.u8()?),
            29 => fields.set("ambient", reader.i8()?),
            39 => fields.set("contrast", i32::from(reader.i8()?) * 25),
            30..=34 => op(fields, &mut reader, format!("op{}", opcode - 29))?,
            40 => fields.set("recolours", replacements(&mut reader, true)?),
            41 => fields.set("retextures", replacements(&mut reader, true)?),
            61 => fields.set("category", reader.u16()?),
            62 => fields.set("rotated", true),
            64 => fields.set("shadow", false),
            65 => fields.set("modelSizeX", reader.u16()?),
            66 => fields.set("modelSizeHeight", reader.u16()?),
            67 => fields.set("modelSizeY", reader.u16()?),
            68 => fields.set("mapSceneId", reader.u16()?),
            69 => fields.set("blockingMask", reader.i8()?),
            70 => fields.set("offsetX", reader.i16()?),
            71 => fields.set("offsetHeight", reader.i16()?),
            72 => fields.set("offsetY", reader.i16()?),
            73 => fields.set("obstructsGround", true),
            74 => fields.set("hollow", true),
            75 => fields.set("supportsItems", reader.u8()?),
            77 => transforms(fields, &mut reader, false)?,
            78 => {
                fields.set("ambientSound", reader.u16()?);
                fields.set("ambientSoundDistance", reader.u8()?);
                fields.set("ambientSoundRetain", reader.u8()?);
            }
            79 => {
                fields.set("ambientSoundChangeTicksMin", reader.u16()?);
                fields.set("ambientSoundChangeTicksMax", reader.u16()?);
                fields.set("ambientSoundDistance", reader.u8()?);
                fields.set("ambientSoundRetain", reader.u8()?);
                let count = usize::from(reader.u8()?);
                fields.set("ambientSounds", list(&u16s(&mut reader, count)?));
            }
            81 => fields.set("contouredGround", u32::from(reader.u8()?) * 256),
            82 => fields.set("mapAreaId", reader.u16()?),
            89 => fields.set("randomizeAnimStart", true),
            90 => fields.set("deferAnimChange", true),
            91 => fields.set("soundDistanceFadeCurve", reader.u8()?),
            92 => transforms(fields, &mut reader, true)?,
            93 => {
                fields.set("soundFadeInCurve", reader.u8()?);
                fields.set("soundFadeInDuration", reader.u16()?);
                fields.set("soundFadeOutCurve", reader.u8()?);
                fields.set("soundFadeOutDuration", reader.u16()?);
            }
            94 => fields.set("unknown94", true),
            95 => fields.set("soundVisibility", reader.u8()?),
            96 => fields.set("raise", reader.u8()?),
            100 => sub_op(fields, &mut reader)?,
            101 => conditional_op(fields, &mut reader)?,
            102 => conditional_sub_op(fields, &mut reader)?,
            249 => fields.set("params", params(&mut reader)?),
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = format!("size={width}x{length}");
    Ok(decoded)
}

/// Frame ids: `count` low shorts then `count` high shorts.
fn frame_ids(reader: &mut Reader<'_>, count: usize) -> Result<Vec<u32>> {
    let low = u16s(reader, count)?;
    low.into_iter()
        .map(|low| Ok(u32::from(low) | u32::from(reader.u16()?) << 16))
        .collect()
}

/// Sequences (config group 12).
pub(crate) fn seq(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    let (mut frames, mut maya) = (0usize, -1i32);
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => {
                frames = usize::from(reader.u16()?);
                fields.set("frameLengths", list(&u16s(&mut reader, frames)?));
                fields.set("frameIds", list(&frame_ids(&mut reader, frames)?));
            }
            2 => fields.set("frameStep", reader.u16()?),
            3 => {
                let count = usize::from(reader.u8()?);
                let labels = (0..count)
                    .map(|_| reader.u8())
                    .collect::<Result<Vec<_>>>()?;
                fields.set("interleaveLeave", list(&labels));
            }
            4 => fields.set("stretches", true),
            5 => fields.set("forcedPriority", reader.u8()?),
            6 => fields.set("leftHandItem", reader.u16_or_none()?),
            7 => fields.set("rightHandItem", reader.u16_or_none()?),
            8 => fields.set("maxLoops", reader.u8()?),
            9 => fields.set("precedenceAnimating", reader.u8()?),
            10 => fields.set("priority", reader.u8()?),
            11 => fields.set("replyMode", reader.u8()?),
            12 => {
                let count = usize::from(reader.u8()?);
                fields.set("chatFrameIds", list(&frame_ids(&mut reader, count)?));
            }
            13 => {
                maya = reader.i32()?;
                fields.set("animMayaId", maya);
            }
            14 => {
                let count = usize::from(reader.u16()?);
                let mut sounds = Vec::with_capacity(count);
                for _ in 0..count {
                    let frame = reader.u16()?;
                    let id = reader.u16()?;
                    let weight = reader.u8()?;
                    let loops = reader.u8()?;
                    let location = reader.u8()?;
                    let retain = reader.u8()?;
                    sounds.push(format!(
                        "{frame}:{id} (weight={weight}, loops={loops}, location={location}, retain={retain})"
                    ));
                }
                fields.set("frameSounds", list(&sounds));
            }
            15 => {
                fields.set("animMayaStart", reader.u16()?);
                fields.set("animMayaEnd", reader.u16()?);
            }
            16 => fields.set("verticalOffset", reader.i8()?),
            17 => {
                let count = usize::from(reader.u8()?);
                let masks = (0..count)
                    .map(|_| reader.u8())
                    .collect::<Result<Vec<_>>>()?;
                fields.set("animMayaMasks", list(&masks));
            }
            18 => fields.set("debugName", reader.string()?),
            19 => fields.set("soundsCrossWorldView", true),
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = if maya >= 0 {
        format!("maya={maya}")
    } else {
        format!("frames={frames}")
    };
    Ok(decoded)
}

/// Script variable type names by their one-byte enum key character.
fn var_type(key: u8) -> String {
    let name = match key {
        b'i' => "int",
        b'1' => "boolean",
        b'A' => "seq",
        b'C' => "colour",
        b'H' => "locshape",
        b'I' => "component",
        b'K' => "idkit",
        b'M' => "midi",
        b'O' => "namedobj",
        b'P' => "synth",
        b'S' => "stat",
        b'c' => "coordgrid",
        b'd' => "graphic",
        b'f' => "fontmetrics",
        b'g' => "enum",
        b'j' => "jingle",
        b'l' => "loc",
        b'm' => "model",
        b'n' => "npc",
        b'o' => "obj",
        b's' => "string",
        b't' => "spotanim",
        b'v' => "inv",
        b'x' => "texture",
        b'y' => "category",
        b'z' => "char",
        0xA3 => "mapsceneicon",
        0xB5 => "mapelement",
        0xD7 => "hitmark",
        b'J' => "struct",
        0xD0 => "dbrow",
        0xD8 => "dbtable",
        b'7' => "varp",
        _ => return format!("type_{key}"),
    };
    name.to_string()
}

/// Enums (config group 8).
pub(crate) fn enum_type(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    let (mut key_type, mut value_type, mut entries) = ("?".to_string(), "?".to_string(), 0usize);
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => {
                key_type = var_type(reader.u8()?);
                fields.set("keyType", &key_type);
            }
            2 => {
                value_type = var_type(reader.u8()?);
                fields.set("valueType", &value_type);
            }
            3 => fields.set("defaultString", reader.string()?),
            4 => fields.set("defaultInt", reader.i32()?),
            5..=7 => {
                entries = usize::from(reader.u16()?);
                let mut values = Vec::with_capacity(entries);
                for _ in 0..entries {
                    let key = reader.i32()?;
                    let value = match opcode {
                        5 => reader.string()?,
                        6 => reader.i32()?.to_string(),
                        _ => reader.i64()?.to_string(),
                    };
                    values.push(format!("{key}={value}"));
                }
                fields.set("values", format!("{{{}}}", values.join(", ")));
            }
            8 => fields.set("defaultLong", reader.i64()?),
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = format!("{key_type} -> {value_type}, {entries} entries");
    Ok(decoded)
}

/// Structs (config group 34).
pub(crate) fn struct_type(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let mut count = 0;
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            249 => {
                count = reader.peek()?;
                decoded.fields.set("params", params(&mut reader)?);
            }
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = format!("{count} params");
    Ok(decoded)
}

/// Health bars (config group 33), keyed by their dump names.
pub(crate) fn headbar(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => fields.set("unused1", reader.u16()?),
            2 => fields.set("showPriority", reader.u8()?),
            3 => fields.set("hidePriority", reader.u8()?),
            4 => fields.set("fadeOut", 0),
            5 => fields.set("stickTime", reader.u16()?),
            6 => fields.set("unused6", reader.u8()?),
            7 => fields.set("full", reader.big_smart_or_none()?),
            8 => fields.set("empty", reader.big_smart_or_none()?),
            11 => fields.set("fadeOut", reader.u16()?),
            14 => fields.set("segments", reader.u8()?),
            15 => fields.set("padding", reader.u8()?),
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = fields.render();
    Ok(decoded)
}

/// Hitmarks (config group 32).
pub(crate) fn hitmark(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let fields = &mut decoded.fields;
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => fields.set("font", reader.big_smart_or_none()?),
            2 => fields.set("textColour", format!("0x{:06x}", reader.u24()?)),
            3 => fields.set("leftSprite", reader.big_smart_or_none()?),
            4 => fields.set("leftSprite2", reader.big_smart_or_none()?),
            5 => fields.set("backgroundSprite", reader.big_smart_or_none()?),
            6 => fields.set("rightSprite", reader.big_smart_or_none()?),
            7 => fields.set("scrollToOffsetX", reader.i16()?),
            8 => {
                // A version-prefixed string; the version byte is always zero.
                if reader.u8()? != 0 {
                    bail!("hitmark format string has a non-zero version byte");
                }
                fields.set("damageFormat", reader.string()?);
            }
            9 => fields.set("displayCycles", reader.u16()?),
            10 => fields.set("scrollToOffsetY", reader.i16()?),
            11 => fields.set("fadeStartCycle", 0),
            12 => fields.set("useDamage", reader.u8()?),
            13 => fields.set("textOffsetY", reader.i16()?),
            14 => fields.set("fadeStartCycle", reader.u16()?),
            17 => transforms(fields, &mut reader, false)?,
            18 => transforms(fields, &mut reader, true)?,
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = fields.render();
    Ok(decoded)
}

/// Varbits (config group 14).
pub(crate) fn varbit(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => {
                let varp = reader.u16()?;
                let low = reader.u8()?;
                let high = reader.u8()?;
                decoded.fields.set("varp", varp);
                decoded.fields.set("lsb", low);
                decoded.fields.set("msb", high);
                decoded.summary = format!("varp={varp}, bits={low}..{high}");
            }
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    Ok(decoded)
}

/// Player variables (config group 16).
pub(crate) fn varp(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            5 => {
                let code = reader.u16()?;
                decoded.fields.set("clientCode", code);
                decoded.summary = format!("clientCode={code}");
            }
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    Ok(decoded)
}

/// Script variable type names by their numeric id, as database columns use.
fn db_type(id: u16) -> String {
    let name = match id {
        0 => "int",
        1 => "boolean",
        6 => "seq",
        7 => "colour",
        8 => "locshape",
        9 => "component",
        10 => "idkit",
        11 => "midi",
        13 => "namedobj",
        14 => "synth",
        17 => "stat",
        22 => "coordgrid",
        23 => "graphic",
        25 => "fontmetrics",
        26 => "enum",
        28 => "jingle",
        30 => "loc",
        31 => "model",
        32 => "npc",
        33 => "obj",
        36 => "string",
        37 => "spotanim",
        39 => "inv",
        40 => "texture",
        41 => "category",
        42 => "char",
        55 => "mapsceneicon",
        59 => "mapelement",
        62 => "hitmark",
        73 => "struct",
        74 => "dbrow",
        118 => "dbtable",
        209 => "varp",
        _ => return format!("type_{id}"),
    };
    name.to_string()
}

const DB_STRING: u16 = 36;

/// Column type ids, then their value tuples: a short-smart tuple count and
/// per tuple one string or int per type.
fn db_column(reader: &mut Reader<'_>, with_values: bool) -> Result<(Vec<u16>, Option<String>)> {
    let count = usize::from(reader.u8()?);
    let types = (0..count)
        .map(|_| reader.short_smart())
        .collect::<Result<Vec<_>>>()?;
    if !with_values {
        return Ok((types, None));
    }
    let tuples = usize::from(reader.short_smart()?);
    let mut rendered = Vec::with_capacity(tuples);
    for _ in 0..tuples {
        let values = types
            .iter()
            .map(|kind| {
                if *kind == DB_STRING {
                    reader.string()
                } else {
                    reader.i32().map(|value| value.to_string())
                }
            })
            .collect::<Result<Vec<_>>>()?;
        rendered.push(values.join(","));
    }
    Ok((types, Some(list(&rendered))))
}

/// Database rows (config group 38).
pub(crate) fn dbrow(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            3 => {
                reader.u8()?; // column count
                loop {
                    let column = reader.u8()?;
                    if column == 255 {
                        break;
                    }
                    let (_, values) = db_column(&mut reader, true)?;
                    decoded
                        .fields
                        .set(format!("column{column}"), values.unwrap_or_default());
                }
            }
            4 => {
                let table = reader.var_int()?;
                decoded.fields.set("table", table);
                decoded.summary = format!("table={table}");
            }
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    Ok(decoded)
}

/// Database tables (config group 39).
pub(crate) fn dbtable(data: &[u8]) -> Result<Decoded> {
    let mut reader = Reader::new(data);
    let mut decoded = Decoded::default();
    let mut columns = 0usize;
    loop {
        let opcode = reader.u8()?;
        match opcode {
            0 => break,
            1 => {
                reader.u8()?; // column count
                loop {
                    let setting = reader.u8()?;
                    if setting == 255 {
                        break;
                    }
                    let column = setting & 0x7F;
                    let (types, default) = db_column(&mut reader, setting & 0x80 != 0)?;
                    let types = types.into_iter().map(db_type).collect::<Vec<_>>();
                    decoded.fields.set(format!("column{column}"), list(&types));
                    if let Some(default) = default {
                        decoded.fields.set(format!("default{column}"), default);
                    }
                    columns += 1;
                }
            }
            _ => return Err(unknown(opcode, &reader)),
        }
    }
    decoded.summary = format!("{columns} columns");
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npc_decodes_fields_and_kotlin_summary() {
        let mut data = vec![2];
        data.extend(b"King Black Dragon\0");
        data.extend([12, 5, 95, 1, 20, 77, 0, 240, 30]);
        data.extend(b"Attack\0");
        data.extend([31]);
        data.extend(b"Hidden\0");
        data.push(0);
        let decoded = npc(&data).unwrap();
        assert_eq!(decoded.name.as_deref(), Some("King Black Dragon"));
        assert_eq!(decoded.summary, "combat=276, size=5, hp=240");
        assert_eq!(
            decoded.fields.render(),
            "name=King Black Dragon; size=5; combatLevel=276; hitpoints=240; op1=Attack"
        );
    }

    #[test]
    fn later_opcodes_replace_earlier_fields() {
        // Opcode 1 sets two short models, opcode 61 replaces them with int ids.
        let data = [1, 2, 0, 1, 0, 2, 61, 1, 0, 1, 0, 0, 0];
        let decoded = npc(&data).unwrap();
        assert_eq!(decoded.fields.render(), "models=[65536]");
    }

    #[test]
    fn unknown_opcodes_fail_with_their_offset() {
        let error = obj(&[2, b'x', 0, 250, 0]).unwrap_err();
        assert_eq!(error.to_string(), "unknown opcode 250 at offset 3");
    }

    #[test]
    fn params_render_strings_ints_and_longs() {
        let mut data = vec![249, 3, 1, 0, 0, 10];
        data.extend(b"attack\0");
        data.extend([0, 0, 1, 180, 0, 0, 0, 70]);
        data.extend([2, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 9, 0]);
        let decoded = struct_type(&data).unwrap();
        assert_eq!(decoded.fields.render(), "params={10=attack, 436=70, 5=9}");
        assert_eq!(decoded.summary, "3 params");
    }

    #[test]
    fn transforms_append_their_default() {
        // Opcode 118: varbit 7, varp none, default 99, two entries (count 1).
        let data = [118, 0, 7, 0xFF, 0xFF, 0, 99, 1, 0, 3, 0xFF, 0xFF, 0];
        let decoded = npc(&data).unwrap();
        assert_eq!(
            decoded.fields.render(),
            "transformVarbit=7; transformVarp=-1; transforms=[3, -1, 99]"
        );
    }

    #[test]
    fn enums_name_their_types_and_count_entries() {
        let mut data = vec![1, b'i', 2, b's', 5, 0, 2, 0, 0, 0, 1];
        data.extend(b"one\0");
        data.extend([0, 0, 0, 2]);
        data.extend(b"two\0");
        data.push(0);
        let decoded = enum_type(&data).unwrap();
        assert_eq!(decoded.summary, "int -> string, 2 entries");
        assert!(decoded.fields.render().ends_with("values={1=one, 2=two}"));
    }

    #[test]
    fn database_columns_take_their_table_names() {
        let mut fields = Fields::default();
        fields.set("table", 5);
        fields.set("column0", "[int]");
        fields.set("default0", "[2]");
        fields.set("column1", "[string]");
        fields.set("column3", "[string]");
        fields.name_columns(&["id".to_string(), String::new()]);
        assert_eq!(
            fields.render(),
            "table=5; id=[int]; id.default=[2]; column1=[string]; column3=[string]"
        );
    }

    #[test]
    fn database_rows_render_typed_tuples() {
        // Opcode 3: column 0 typed (int, string) with one tuple; opcode 4: table 5.
        let mut data = vec![3, 1, 0, 2, 0, 36, 1, 0, 0, 0, 42];
        data.extend(b"quest\0");
        data.extend([255, 4, 5, 0]);
        let decoded = dbrow(&data).unwrap();
        assert_eq!(decoded.fields.render(), "column0=[42,quest]; table=5");
        assert_eq!(decoded.summary, "table=5");
    }
}
