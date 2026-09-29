//! Placements from a local cache's map index (5) in or-cache's layout: one
//! group per map square (`x << 8 | z`) holding terrain (file 0) and the loc
//! list (file 1), plus the npc (5) and obj (6) spawn lists a server-packed
//! cache adds. The server's cache pipeline writes these groups already
//! decrypted, so no XTEA keys are needed. Decoding ports or-cache's
//! `MapTileDecoder`, `MapLocListDecoder`, `MapNpcListDecoder`, and
//! `MapObjListDecoder`, and places locs the way `GameMapDecoder.putLocs` does.

use anyhow::{Context, Result, bail};

use super::js5::{GroupEntry, Reader, Store};

const MAP_INDEX: u8 = 5;
/// or-cache's `LAST_ROOT_MAP_GROUP`: groups above it hold other data.
const LAST_MAP_GROUP: u32 = 25286;
const TERRAIN_FILE: u32 = 0;
const LOC_FILE: u32 = 1;
const NPC_FILE: u32 = 5;
const OBJ_FILE: u32 = 6;
const SQUARE_LENGTH: u32 = 64;
/// The plane whose terrain carries the LINK_BELOW ("bridge") rule for every plane.
const BRIDGE_FLAG_LEVEL: usize = 1;
/// Terrain rule drawing a tile column one plane lower than authored.
const LINK_BELOW: i16 = 0x2;
/// or-cache's `Direction` ids, in order.
const DIRECTIONS: [&str; 8] = [
    "NorthWest",
    "North",
    "NorthEast",
    "West",
    "East",
    "SouthWest",
    "South",
    "SouthEast",
];

/// A kind of map placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MapKind {
    Loc,
    Npc,
    Obj,
}

impl MapKind {
    pub fn parse(value: &str) -> Result<Self> {
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "loc" | "object" | "scenery" => Self::Loc,
            "npc" => Self::Npc,
            "obj" | "item" => Self::Obj,
            _ => bail!(
                "Invalid 'type' value '{}'. Use loc (scenery), npc, or obj (ground items).",
                value.trim()
            ),
        })
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Loc => "loc",
            Self::Npc => "npc",
            Self::Obj => "obj",
        }
    }
}

/// One placement, in world coordinates on the plane the game uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Placement {
    pub id: u32,
    pub x: u32,
    pub y: u32,
    pub plane: u8,
    pub detail: Detail,
    /// Whether the square holds the terrain and locs `GameMapDecoder` needs to load it at all.
    pub loaded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Detail {
    Loc {
        shape: u8,
        rotation: u8,
    },
    /// The spawn's respawn direction, or `None` to use its npc type's.
    Npc {
        direction: Option<u8>,
    },
    Obj {
        count: u32,
    },
}

/// or-cache's `Direction` name for an npc direction id.
pub(super) fn direction_name(direction: u8) -> String {
    DIRECTIONS.get(usize::from(direction)).map_or_else(
        || format!("unknown ({direction})"),
        |name| (*name).to_string(),
    )
}

/// What one search keeps.
pub(super) struct MapFilter<'a> {
    pub kind: MapKind,
    /// Only these definition ids, ascending; `None` for any.
    pub ids: Option<&'a [u32]>,
    /// Inclusive world bounds: min x, min y, max x, max y.
    pub area: Option<[u32; 4]>,
    pub plane: Option<u8>,
}

impl MapFilter<'_> {
    fn keeps_id(&self, id: u32) -> bool {
        self.ids.is_none_or(|ids| ids.binary_search(&id).is_ok())
    }

    fn keeps_tile(&self, x: u32, y: u32) -> bool {
        self.area.is_none_or(|[min_x, min_y, max_x, max_y]| {
            (min_x..=max_x).contains(&x) && (min_y..=max_y).contains(&y)
        })
    }
}

struct Square {
    x: u32,
    z: u32,
    /// Plane-1 tiles flagged LINK_BELOW: bit `z` of `bridges[x]`.
    bridges: [u64; 64],
    /// The raw loc list (file 1), decoded per search: it is a quarter of the decoded size.
    locs: Vec<u8>,
    npcs: Vec<u64>,
    objs: Vec<u64>,
    loaded: bool,
}

/// Every map square of one cache.
pub(super) struct MapIndex {
    squares: Vec<Square>,
    /// Whether any square carries npc or obj spawn lists (server-packed caches only).
    pub spawn_lists: bool,
    /// Squares that failed to decode, summarized.
    pub failure: Option<String>,
}

impl MapIndex {
    pub fn load(store: &mut Store) -> Result<Self> {
        let mut squares = Vec::new();
        let mut spawn_lists = false;
        let mut failures = 0usize;
        let mut first_failure = None;
        for group in store
            .groups(MAP_INDEX)?
            .into_iter()
            .filter(|group| group.id <= LAST_MAP_GROUP)
        {
            spawn_lists |= group
                .files
                .iter()
                .any(|file| matches!(*file, NPC_FILE | OBJ_FILE));
            match square(store, &group) {
                Ok(square) => squares.push(square),
                Err(error) => {
                    failures += 1;
                    first_failure.get_or_insert_with(|| {
                        format!("square {}_{}: {error:#}", group.id >> 8, group.id & 0xFF)
                    });
                }
            }
        }
        Ok(Self {
            squares,
            spawn_lists,
            failure: first_failure
                .map(|first| format!("{failures} map squares failed to decode (first: {first})")),
        })
    }

    /// Visits every placement `filter` keeps. Returns how many kept locs the
    /// game drops because they sit on plane 0 under a bridge tile.
    pub fn visit(&self, filter: &MapFilter<'_>, mut visit: impl FnMut(Placement)) -> Result<usize> {
        let mut buried = 0;
        for square in &self.squares {
            if let Some([min_x, min_y, max_x, max_y]) = filter.area {
                let (base_x, base_y) = (square.x * SQUARE_LENGTH, square.z * SQUARE_LENGTH);
                if base_x > max_x
                    || base_y > max_y
                    || base_x + SQUARE_LENGTH <= min_x
                    || base_y + SQUARE_LENGTH <= min_y
                {
                    continue;
                }
            }
            match filter.kind {
                MapKind::Loc => buried += square.visit_locs(filter, &mut visit)?,
                MapKind::Npc => {
                    for &packed in &square.npcs {
                        let direction = ((packed >> 30) & 0xF) as u8;
                        square.visit_spawn(
                            filter,
                            packed,
                            &mut visit,
                            Detail::Npc {
                                direction: direction.checked_sub(1),
                            },
                        );
                    }
                }
                MapKind::Obj => {
                    for &packed in &square.objs {
                        square.visit_spawn(
                            filter,
                            packed,
                            &mut visit,
                            Detail::Obj {
                                count: (packed >> 30) as u32,
                            },
                        );
                    }
                }
            }
        }
        Ok(buried)
    }
}

impl Square {
    fn visit_locs(
        &self,
        filter: &MapFilter<'_>,
        visit: &mut impl FnMut(Placement),
    ) -> Result<usize> {
        let mut buried = 0;
        decode_locs(&self.locs, |id, coords, attributes| {
            if !filter.keeps_id(id) {
                return;
            }
            let (local_x, local_z) = ((coords >> 6) & 0x3F, coords & 0x3F);
            let (x, y) = (
                self.x * SQUARE_LENGTH + local_x,
                self.z * SQUARE_LENGTH + local_z,
            );
            if !filter.keeps_tile(x, y) {
                return;
            }
            let bridged = (self.bridges[local_x as usize] >> local_z) & 1 == 1;
            let Some(plane) = (((coords >> 12) & 0x3) as u8).checked_sub(u8::from(bridged)) else {
                buried += 1;
                return;
            };
            if filter.plane.is_some_and(|wanted| wanted != plane) {
                return;
            }
            visit(Placement {
                id,
                x,
                y,
                plane,
                detail: Detail::Loc {
                    shape: (attributes >> 2) & 0x1F,
                    rotation: attributes & 0x3,
                },
                loaded: self.loaded,
            });
        })?;
        Ok(buried)
    }

    /// An npc or obj spawn, packed as id (16 bits), local z and x (6 each), then level (2).
    fn visit_spawn(
        &self,
        filter: &MapFilter<'_>,
        packed: u64,
        visit: &mut impl FnMut(Placement),
        detail: Detail,
    ) {
        let id = (packed & 0xFFFF) as u32;
        let x = self.x * SQUARE_LENGTH + ((packed >> 22) & 0x3F) as u32;
        let y = self.z * SQUARE_LENGTH + ((packed >> 16) & 0x3F) as u32;
        let plane = ((packed >> 28) & 0x3) as u8;
        if filter.keeps_id(id)
            && filter.keeps_tile(x, y)
            && filter.plane.is_none_or(|wanted| wanted == plane)
        {
            visit(Placement {
                id,
                x,
                y,
                plane,
                detail,
                loaded: self.loaded,
            });
        }
    }
}

fn square(store: &mut Store, group: &GroupEntry) -> Result<Square> {
    let mut files = store.files(MAP_INDEX, group)?;
    let mut take = |id: u32| {
        files
            .iter_mut()
            .find(|(file, _)| *file == id)
            .map(|(_, data)| std::mem::take(data))
    };
    let (terrain, locs, npcs, objs) = (
        take(TERRAIN_FILE),
        take(LOC_FILE),
        take(NPC_FILE),
        take(OBJ_FILE),
    );
    let loaded = terrain.is_some() && locs.is_some();
    let locs = locs.unwrap_or_default();
    decode_locs(&locs, |_, _, _| {}).context("loc list")?;
    Ok(Square {
        x: group.id >> 8,
        z: group.id & 0xFF,
        bridges: terrain
            .as_deref()
            .map(bridges)
            .transpose()
            .context("terrain")?
            .unwrap_or([0; 64]),
        locs,
        npcs: npcs
            .as_deref()
            .map(spawn_list)
            .transpose()
            .context("npc spawns")?
            .unwrap_or_default(),
        objs: objs
            .as_deref()
            .map(spawn_list)
            .transpose()
            .context("obj spawns")?
            .unwrap_or_default(),
        loaded,
    })
}

/// Plane-1 LINK_BELOW flags, read the way `MapTileDecoder` walks the terrain
/// stream (planes 2-3 are never needed, so reading stops after plane 1).
fn bridges(terrain: &[u8]) -> Result<[u64; 64]> {
    let mut reader = Reader::new(terrain);
    let mut bridges = [0u64; 64];
    for level in 0..=BRIDGE_FLAG_LEVEL {
        for column in &mut bridges {
            for z in 0..64 {
                while reader.remaining() > 0 {
                    match reader.i16()? {
                        0 => break,
                        1 => {
                            reader.u8()?;
                            break;
                        }
                        ..=49 => {
                            reader.u16()?;
                        }
                        opcode @ ..=81
                            if level == BRIDGE_FLAG_LEVEL && (opcode - 49) & LINK_BELOW != 0 =>
                        {
                            *column |= 1 << z;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(bridges)
}

/// Walks a loc list: ascending ids as incrementing short smarts, each with its
/// placements as coordinate deltas (`level << 12 | x << 6 | z`) and an
/// attribute byte (`shape << 2 | rotation`).
fn decode_locs(data: &[u8], mut visit: impl FnMut(u32, u32, u8)) -> Result<()> {
    let mut reader = Reader::new(data);
    let mut id = u32::MAX;
    while reader.remaining() > 0 {
        let offset = incrementing_short_smart(&mut reader)?;
        if offset == 0 {
            break;
        }
        id = id.wrapping_add(offset);
        let mut coords = 0u32;
        while reader.remaining() > 0 {
            let delta = reader.short_smart()?;
            if delta == 0 {
                break;
            }
            coords = coords.wrapping_add(u32::from(delta) - 1);
            visit(id, coords, reader.u8()?);
        }
    }
    Ok(())
}

fn incrementing_short_smart(reader: &mut Reader<'_>) -> Result<u32> {
    let mut value = 0;
    loop {
        match u32::from(reader.short_smart()?) {
            0x7FFF => value += 0x7FFF,
            last => return Ok(value + last),
        }
    }
}

/// An npc or obj spawn list: a count, then one packed 64-bit spawn each.
fn spawn_list(data: &[u8]) -> Result<Vec<u64>> {
    let mut reader = Reader::new(data);
    let count = usize::from(reader.u16()?);
    if reader.remaining() < count * 8 {
        bail!(
            "{count} spawns need {} bytes, found {}; the list predates or-cache's 64-bit spawns and must be repacked",
            count * 8,
            reader.remaining()
        );
    }
    (0..count).map(|_| Ok(reader.i64()? as u64)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Terrain for one square: every tile ends at once, except plane-1 tiles in `bridged`.
    fn terrain(bridged: &[(usize, usize)]) -> Vec<u8> {
        let mut data = Vec::new();
        for level in 0..4 {
            for x in 0..64 {
                for z in 0..64 {
                    if level == 1 && bridged.contains(&(x, z)) {
                        // An overlay, then rule 2 (LINK_BELOW) as opcode 51, then the end.
                        data.extend_from_slice(&[0, 2, 0, 7, 0, 49 + 2]);
                    }
                    data.extend_from_slice(&[0, 0]);
                }
            }
        }
        data
    }

    /// A short smart: one byte below 128, else two bytes offset by `0x8000`.
    fn smart(data: &mut Vec<u8>, value: u32) {
        if value < 0x80 {
            data.push(value as u8);
        } else {
            data.extend_from_slice(&(value as u16 + 0x8000).to_be_bytes());
        }
    }

    /// One loc id and its `(level, local x, local z, attributes)` placements.
    type LocSpec<'a> = (u32, &'a [(u32, u32, u32, u8)]);
    /// `(id, x, y, plane, detail, loaded)` of a visited placement.
    type Found = (u32, u32, u32, u8, Detail, bool);

    /// A loc list from its loc ids (ascending) and their placements.
    fn loc_list(locs: &[LocSpec<'_>]) -> Vec<u8> {
        let mut data = Vec::new();
        let mut last_id = u32::MAX;
        for (id, placements) in locs {
            let mut delta = id.wrapping_sub(last_id);
            while delta >= 0x7FFF {
                smart(&mut data, 0x7FFF);
                delta -= 0x7FFF;
            }
            smart(&mut data, delta);
            last_id = *id;
            let mut last_coords = 0;
            for &(level, x, z, attributes) in *placements {
                let coords = level << 12 | x << 6 | z;
                smart(&mut data, coords - last_coords + 1);
                data.push(attributes);
                last_coords = coords;
            }
            data.push(0);
        }
        data.push(0);
        data
    }

    fn found(index: &MapIndex, filter: &MapFilter<'_>) -> (Vec<Found>, usize) {
        let mut found = Vec::new();
        let buried = index
            .visit(filter, |placement| {
                found.push((
                    placement.id,
                    placement.x,
                    placement.y,
                    placement.plane,
                    placement.detail,
                    placement.loaded,
                ));
            })
            .unwrap();
        (found, buried)
    }

    #[test]
    fn locs_land_on_the_plane_the_game_draws_and_spawns_unpack() {
        // Loc 5 on planes 0 and 1 of the bridged tile (2,3); loc 40000 (an id
        // delta past one smart) at (63,63) on plane 2.
        let locs = loc_list(&[
            (5, &[(0, 2, 3, 10 << 2 | 1), (1, 2, 3, 10 << 2 | 1)]),
            (40000, &[(2, 63, 63, 22 << 2)]),
        ]);
        decode_locs(&locs, |_, _, _| {}).unwrap();
        let north_npc = 7u64 | 5 << 16 | 9 << 22 | 1 << 28 | 2 << 30;
        let obj_stack = 995u64 | 1 << 16 | 1 << 22 | 250 << 30;
        let index = MapIndex {
            squares: vec![Square {
                x: 50,
                z: 52,
                bridges: bridges(&terrain(&[(2, 3)])).unwrap(),
                locs,
                npcs: vec![north_npc, 8],
                objs: vec![obj_stack],
                loaded: false,
            }],
            spawn_lists: true,
            failure: None,
        };
        let any = MapFilter {
            kind: MapKind::Loc,
            ids: None,
            area: None,
            plane: None,
        };
        let tall = Detail::Loc {
            shape: 10,
            rotation: 1,
        };
        let decor = Detail::Loc {
            shape: 22,
            rotation: 0,
        };
        assert_eq!(
            found(&index, &any),
            (
                vec![
                    (5, 3202, 3331, 0, tall, false),
                    (40000, 3263, 3391, 2, decor, false)
                ],
                1
            ),
            "the bridge lowers plane 1 and drops plane 0"
        );
        let narrow = MapFilter {
            ids: Some(&[40000]),
            area: Some([3263, 3391, 3300, 3400]),
            plane: Some(2),
            ..any
        };
        assert_eq!(found(&index, &narrow).0.len(), 1);
        assert!(
            found(
                &index,
                &MapFilter {
                    plane: Some(1),
                    ..narrow
                }
            )
            .0
            .is_empty()
        );
        assert!(
            found(
                &index,
                &MapFilter {
                    area: Some([0, 0, 3262, 3500]),
                    ..narrow
                }
            )
            .0
            .is_empty()
        );

        let npcs = MapFilter {
            kind: MapKind::Npc,
            ..any
        };
        assert_eq!(
            found(&index, &npcs).0,
            [
                (7, 3209, 3333, 1, Detail::Npc { direction: Some(1) }, false),
                (8, 3200, 3328, 0, Detail::Npc { direction: None }, false),
            ]
        );
        assert_eq!(direction_name(1), "North");
        let objs = MapFilter {
            kind: MapKind::Obj,
            ..any
        };
        assert_eq!(
            found(&index, &objs).0,
            [(995, 3201, 3329, 0, Detail::Obj { count: 250 }, false)]
        );
    }

    #[test]
    fn short_spawn_lists_are_rejected() {
        assert!(spawn_list(&[0, 2, 0, 0, 0, 0, 0, 0, 0, 1]).is_err());
        assert_eq!(spawn_list(&[0, 0]).unwrap(), Vec::<u64>::new());
    }
}
