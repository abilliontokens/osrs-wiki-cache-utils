/// Merged gameval name-to-ID mappings from a game-server checkout.
///
/// Ports OpenRune's `GameValProvider.loadIsolated` merge exactly: binary
/// `gamevals.dat`, generated `gamevals_generated.dat`, every `gamevals.toml` under
/// `content/` and `api/` (skipping `build/`, `out/`, and `target/` outputs), and every
/// file under `.data/gamevals/`, in that order.
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow, bail};
use std::sync::Mutex;

/// Gameval write state for an ID Kotlin leaves unclaimed.
pub(crate) const UNASSIGNED_ID: i64 = -1;

/// Base file holding every official gameval ID.
const GAMEVALS_DAT: &str = "gamevals.dat";
/// Overlay holding generated (content-added) IDs; never raises max base IDs.
const GENERATED_DAT: &str = "gamevals_generated.dat";

/// Every table prefix Kotlin's `RSCMType` accepts.
const RSCM_PREFIXES: [&str; 39] = [
    "area",
    "bas",
    "category",
    "clientscript",
    "component",
    "content",
    "controller",
    "droptrigger",
    "currency",
    "dbcol",
    "dbrow",
    "dbtable",
    "enum",
    "font",
    "headbar",
    "hitmark",
    "interface",
    "inv",
    "jingle",
    "loc",
    "mesanim",
    "midi",
    "models",
    "npc",
    "obj",
    "param",
    "projanim",
    "queue",
    "seq",
    "spotanim",
    "stat",
    "synth",
    "timer",
    "varbit",
    "varcon",
    "varn",
    "varobj",
    "varp",
    "walktrigger",
];

/// One merged `(full key, id)` row, in full-key sort order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServerGameVal {
    pub table: String,
    pub key: String,
    pub full_key: String,
    pub id: i64,
}

/// The merged server gamevals behind one server root.
#[derive(Debug, Clone)]
pub(crate) struct ServerGameValIndex {
    entries: Vec<ServerGameVal>,
}

impl ServerGameValIndex {
    /// Whether this root holds no mapped gamevals at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every merged entry, sorted by full key.
    pub(crate) fn entries(&self) -> &[ServerGameVal] {
        &self.entries
    }

    /// Every full key mapped to `id` in `table`, sorted and deduplicated.
    pub(crate) fn full_keys(&self, table: &str, id: i64) -> Vec<String> {
        let mut keys = self
            .entries
            .iter()
            .filter(|entry| entry.table.eq_ignore_ascii_case(table) && entry.id == id)
            .map(|entry| entry.full_key.clone())
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();
        keys
    }

    /// Loads and merges this server root's gamevals, or `None` when it holds no dat.
    pub(crate) fn load(root: &Path) -> Result<Option<Self>> {
        let binary = root.join(".data").join("gamevals-binary");
        if !binary.join(GAMEVALS_DAT).is_file() {
            return Ok(None);
        }
        let mut merge = Merge::default();
        merge.decode_dat(&binary.join(GAMEVALS_DAT), true)?;
        let generated = binary.join(GENERATED_DAT);
        if generated.is_file() {
            merge.decode_dat(&generated, false)?;
        }
        let rscm = root.join(".data").join("gamevals");
        if rscm.is_dir() {
            for path in walk_sorted(&rscm)? {
                if path.is_file() {
                    merge.process_rscm(&path)?;
                }
            }
        }
        for directory in ["content", "api"] {
            let directory = root.join(directory);
            if !directory.is_dir() {
                continue;
            }
            for path in walk_sorted(&directory)? {
                if path.file_name().and_then(|name| name.to_str()) != Some("gamevals.toml") {
                    continue;
                }
                if is_generated_output_path(&path) {
                    continue;
                }
                merge.process_toml(&path)?;
            }
        }
        let mut entries = merge
            .mappings
            .into_iter()
            .flat_map(|(table, mappings)| {
                mappings
                    .into_values()
                    .map(move |(full_key, id, key)| ServerGameVal {
                        full_key,
                        table: table.clone(),
                        key,
                        id,
                    })
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.full_key.cmp(&right.full_key));
        Ok(Some(Self { entries }))
    }

    /// Whether `table` is a known RSCM prefix or a table actually mapped here.
    pub(crate) fn knows_table(&self, table: &str) -> bool {
        RSCM_PREFIXES
            .iter()
            .any(|prefix| prefix.eq_ignore_ascii_case(table))
            || self
                .entries
                .iter()
                .any(|entry| entry.table.eq_ignore_ascii_case(table))
    }

    /// Every known table: RSCM prefixes plus the mapped ones, sorted.
    pub(crate) fn known_tables(&self) -> Vec<String> {
        let mut tables = RSCM_PREFIXES
            .iter()
            .map(ToString::to_string)
            .chain(self.entries.iter().map(|entry| entry.table.clone()))
            .collect::<Vec<_>>();
        tables.sort();
        tables.dedup();
        tables
    }
}

/// Lazily loads one server root's gamevals; the integrator's reload tool calls `clear()`.
#[derive(Debug)]
pub(crate) struct ServerGameVals {
    root: Option<PathBuf>,
    cache: Mutex<Option<Arc<ServerGameValIndex>>>,
}

impl ServerGameVals {
    /// Wraps an optional server root; nothing touches disk until the first `get()`.
    pub(crate) fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            cache: Mutex::new(None),
        }
    }

    /// The loaded gamevals (`None` when no root is configured or it holds no dat).
    pub(crate) fn get(&self) -> Result<Option<Arc<ServerGameValIndex>>> {
        let Some(root) = self.root.as_deref() else {
            return Ok(None);
        };
        if let Some(index) = self.cache.lock().unwrap().clone() {
            return Ok(Some(index));
        }
        let loaded = ServerGameValIndex::load(root)?.map(Arc::new);
        *self.cache.lock().unwrap() = loaded.clone();
        Ok(loaded)
    }

    /// Drops the loaded gamevals so the next `get()` re-reads them from disk.
    pub(crate) fn clear(&self) {
        *self.cache.lock().unwrap() = None;
    }
}

/// Insertion-ordered full-key mapping of one table, mirroring Kotlin's `LinkedHashMap`.
#[derive(Debug, Default)]
struct TableMappings {
    /// Full key to insertion order, id, and key without the table prefix.
    entries: HashMap<String, (usize, i64, String)>,
    /// Id to the insertion order of the first key that held it.
    first_by_id: HashMap<i64, usize>,
    order: usize,
}

impl TableMappings {
    fn get(&self, full_key: &str) -> Option<i64> {
        self.entries.get(full_key).map(|(_, id, _)| *id)
    }

    fn put_absent(&mut self, table: &str, full_key: &str, id: i64) {
        if let std::collections::hash_map::Entry::Vacant(slot) =
            self.entries.entry(full_key.to_string())
        {
            let key = full_key
                .strip_prefix(&format!("{table}."))
                .unwrap_or(full_key)
                .to_string();
            slot.insert((self.order, id, key));
            self.first_by_id.entry(id).or_insert(self.order);
            self.order += 1;
        }
    }

    fn into_values(self) -> impl Iterator<Item = (String, i64, String)> {
        self.entries
            .into_iter()
            .map(|(full_key, (_, id, key))| (full_key, id, key))
    }

    /// The first-inserted full key holding `id`, for conflict messages.
    fn key_of(&self, id: i64) -> Option<&str> {
        let order = self.first_by_id.get(&id)?;
        self.entries
            .iter()
            .find(|(_, (entry_order, _, _))| entry_order == order)
            .map(|(full_key, _)| full_key.as_str())
    }

    fn max_id(&self) -> i64 {
        self.entries
            .values()
            .map(|(_, id, _)| *id)
            .max()
            .unwrap_or(-1)
    }
}

#[derive(Debug, Default)]
struct Merge {
    mappings: BTreeMap<String, TableMappings>,
    max_base_ids: HashMap<String, i64>,
}

impl Merge {
    fn decode_dat(&mut self, path: &Path, update_max_base_id: bool) -> Result<()> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("gamevals.dat");
        for (table, entries) in read_dat(path)? {
            self.mappings.entry(table.clone()).or_default();
            for item in &entries {
                let (key, value) = parse_rscm_line(item, 0).with_context(|| {
                    format!("failed to parse item in table '{table}' from {name}: '{item}'")
                })?;
                self.mappings.entry(table.clone()).or_default().put_absent(
                    &table,
                    &format!("{table}.{key}"),
                    value,
                );
            }
            if update_max_base_id {
                let max = self.mappings[&table].max_id();
                self.max_base_ids.insert(table, max);
            }
        }
        Ok(())
    }

    fn process_toml(&mut self, path: &Path) -> Result<()> {
        let text = read_lossy(path)?;
        let source = path.display().to_string();
        let mut current: Option<String> = None;
        for line in text.split(&['\n', '\r'][..]) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(header) = section_header(trimmed) {
                current = header;
                continue;
            }
            let Some(table) = current.clone() else {
                continue;
            };
            let Some((key, value)) = toml_entry(trimmed, &source)? else {
                continue;
            };
            self.mappings.entry(table.clone()).or_default();
            self.put_mapping(&table, &key, value, path)?;
        }
        Ok(())
    }

    fn process_rscm(&mut self, path: &Path) -> Result<()> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let table = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let text = read_lossy(path)?;
        let lines = text
            .split(&['\n', '\r'][..])
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        if lines.is_empty() {
            return Ok(());
        }
        self.mappings.entry(table.to_string()).or_default();
        for (index, line) in lines.iter().enumerate() {
            let (key, value) = parse_rscm_line(line, index + 1).map_err(|error| {
                anyhow!(
                    "failed to parse line {} in {name}: '{line}': {error:#}",
                    index + 1
                )
            })?;
            self.put_mapping(table, &key, value, path)?;
        }
        Ok(())
    }

    fn put_mapping(&mut self, table: &str, key: &str, value: i64, path: &Path) -> Result<()> {
        let mappings = self.mappings.entry(table.to_string()).or_default();
        let full_key = format!("{table}.{key}");
        if value == UNASSIGNED_ID {
            if mappings
                .get(&full_key)
                .is_none_or(|existing| existing == UNASSIGNED_ID)
            {
                mappings.put_absent(table, &full_key, UNASSIGNED_ID);
            }
            let _ = path;
            return Ok(());
        }
        let max_id = self.max_base_ids.get(table).copied().unwrap_or(-1);
        if value <= max_id {
            bail!(
                "custom value '{value}' for key '{key}' in table '{table}' must exceed the current max base ID {max_id}. Cannot override existing osrs IDs."
            );
        }
        if let Some(existing) = mappings.get(&full_key) {
            if existing == UNASSIGNED_ID {
                let order = mappings.entries[&full_key].0;
                mappings
                    .entries
                    .get_mut(&full_key)
                    .expect("mapping present")
                    .1 = value;
                mappings.first_by_id.entry(value).or_insert(order);
                mappings.first_by_id.remove(&UNASSIGNED_ID);
                return Ok(());
            }
            if existing == value {
                return Ok(());
            }
            bail!(
                "mapping conflict in table '{table}': key '{full_key}' already exists with value '{existing}' (attempted '{value}'). Keys must be unique."
            );
        }
        if let Some(existing_key) = mappings.key_of(value) {
            bail!(
                "mapping conflict in table '{table}': value '{value}' is already mapped to key '{existing_key}'. Values must be unique."
            );
        }
        mappings.put_absent(table, &full_key, value);
        Ok(())
    }
}

/// Reads a file the way Kotlin's UTF-8 reader does: malformed bytes become U+FFFD.
fn read_lossy(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read gamevals {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Depth-first file walk with sorted directory entries. Unlike Kotlin's `File.walk`,
/// directory symlinks are not followed, so a symlink cycle cannot loop forever.
fn walk_sorted(directory: &Path) -> Result<Vec<PathBuf>> {
    fn visit(directory: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
        let mut children = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|child| child.file_name());
        for child in children {
            let path = child.path();
            if child.file_type()?.is_dir() {
                visit(&path, paths)?;
            } else {
                paths.push(path);
            }
        }
        Ok(())
    }
    let mut paths = Vec::new();
    visit(directory, &mut paths)
        .with_context(|| format!("walk gamevals directory {}", directory.display()))?;
    Ok(paths)
}

/// Kotlin's `isGeneratedOutputPath` on the absolute path: any `build/`, `out/, or `target/`.
fn is_generated_output_path(path: &Path) -> bool {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let normalized = absolute
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    normalized.contains("/build/")
        || normalized.contains("/out/")
        || normalized.contains("/target/")
}

/// A `[gamevals.<known-prefix>]` header sets the table; any other header clears it.
fn section_header(trimmed: &str) -> Option<Option<String>> {
    let inner = trimmed.strip_prefix("[gamevals.")?.strip_suffix(']')?;
    if inner.is_empty() || inner.contains(['.', ']']) {
        return None;
    }
    Some(
        RSCM_PREFIXES
            .iter()
            .find(|prefix| **prefix == inner)
            .map(ToString::to_string),
    )
}

/// One `key = value` TOML entry; comments, bare words, and non-integers are skipped.
fn toml_entry(line: &str, source: &str) -> Result<Option<(String, i64)>> {
    if line.starts_with('[') || line.starts_with('#') {
        return Ok(None);
    }
    let Some(equals) = line.find('=') else {
        return Ok(None);
    };
    if equals == 0 {
        return Ok(None);
    }
    let key = line[..equals].trim();
    if key.is_empty() {
        bail!("invalid empty key in {source}: '{line}'");
    }
    Ok(java_int(line[equals + 1..].trim()).map(|value| (key.to_string(), value)))
}

/// Splits on one character the way Kotlin's split does: trailing empties are dropped.
fn kotlin_split(text: &str, delimiter: char) -> Vec<&str> {
    let mut parts: Vec<&str> = text.split(delimiter).collect();
    while parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    parts
}

/// `key=value`, or the `key:subprop=value` shape whose value Kotlin always rejects.
fn parse_rscm_line(line: &str, line_number: usize) -> Result<(String, i64)> {
    if line.contains('=') {
        let parts = kotlin_split(line, '=');
        if parts.len() != 2 {
            bail!("invalid line format at {line_number}: '{line}'. Expected 'key=value'");
        }
        let value = java_int(parts[1].trim())
            .with_context(|| format!("for input string: \"{}\"", parts[1].trim()))?;
        return Ok((parts[0].trim().to_string(), value));
    }
    if line.contains(':') {
        let parts = kotlin_split(line, ':');
        if parts.len() != 2 {
            bail!("invalid line format at {line_number}: '{line}'. Expected 'key=value'");
        }
        let key = parts[0].trim();
        let value_parts = kotlin_split(parts[1].trim(), '=');
        if value_parts.len() != 2 {
            bail!(
                "invalid sub-property value format at {line_number}: '{}'",
                parts[1]
            );
        }
        let value = java_int(value_parts[1].trim())
            .with_context(|| format!("for input string: \"{}\"", value_parts[1].trim()))?;
        return Ok((key.to_string(), value));
    }
    bail!(
        "invalid line format at {line_number}: '{line}'. Expected 'key=value' or 'key:subprop=value'"
    );
}

/// Java's `Integer.parseInt`: one optional ASCII sign, ASCII digits, within i32 range.
fn java_int(text: &str) -> Option<i64> {
    let (digits, negative) = match text.strip_prefix(['+', '-']) {
        Some(rest) => (rest, text.starts_with('-')),
        None => (text, false),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let magnitude = digits.parse::<i64>().ok()?;
    let value = if negative { -magnitude } else { magnitude };
    (i32::MIN as i64 <= value && value <= i32::MAX as i64).then_some(value)
}

/// Reads one `gamevals*.dat`: table count, then per table a name and `key=value` strings.
fn read_dat(path: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let bytes = fs::read(path).with_context(|| format!("read gamevals {}", path.display()))?;
    let mut reader = DatReader {
        bytes: &bytes,
        pos: 0,
        path: path.display().to_string(),
    };
    let tables = reader.i32()?;
    let mut tables_map = BTreeMap::new();
    for _ in 0..tables.max(0) {
        let table = reader.sized_utf()?;
        let count = reader.i32()?;
        let mut entries = Vec::new();
        for _ in 0..count.max(0) {
            entries.push(reader.sized_utf()?);
        }
        tables_map.insert(table, entries);
    }
    Ok(tables_map)
}

struct DatReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    path: String,
}

impl DatReader<'_> {
    fn take(&mut self, count: usize) -> Result<&[u8]> {
        let end = self
            .pos
            .checked_add(count)
            .context("gamevals offset overflow")?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .with_context(|| format!("gamevals {} ends at byte {}", self.path, self.pos))?;
        self.pos = end;
        Ok(bytes)
    }

    fn i32(&mut self) -> Result<i32> {
        let bytes = self.take(4)?;
        Ok(i32::from_be_bytes(
            bytes.try_into().expect("four bytes taken"),
        ))
    }

    fn sized_utf(&mut self) -> Result<String> {
        let bytes = self.take(2)?;
        let length = i16::from_be_bytes(bytes.try_into().expect("two bytes taken"));
        if length < 0 {
            bail!("negative string length {length} in gamevals {}", self.path);
        }
        Ok(String::from_utf8_lossy(self.take(length as usize)?).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    /// Minimal `.data/gamevals-binary` mirroring `GameValToolTest.writeMockDat`.
    fn fixture(root: &Path) {
        fs::create_dir_all(root.join(".data").join("gamevals-binary")).unwrap();
        write_dat(
            &root
                .join(".data")
                .join("gamevals-binary")
                .join(GAMEVALS_DAT),
            &[
                ("npc", &["kraken=1234", "cave_kraken=5678"]),
                ("obj", &["kraken_tentacle=9012"]),
            ],
        );
        write_dat(
            &root
                .join(".data")
                .join("gamevals-binary")
                .join("gamevals_columns.dat"),
            &[("dbcolumn", &[])],
        );
    }

    /// Test-only writer matching the real `GameValDat.write` layout.
    fn write_dat(path: &Path, tables: &[(&str, &[&str])]) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(tables.len() as i32).to_be_bytes());
        for (table, entries) in tables {
            let name = table.as_bytes();
            bytes.extend_from_slice(&(name.len() as i16).to_be_bytes());
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(&(entries.len() as i32).to_be_bytes());
            for entry in *entries {
                let entry = entry.as_bytes();
                bytes.extend_from_slice(&(entry.len() as i16).to_be_bytes());
                bytes.extend_from_slice(entry);
            }
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(&bytes).unwrap();
    }

    #[test]
    fn loads_binary_dat_tables() {
        let root = tempdir().unwrap();
        fixture(root.path());
        let index = ServerGameValIndex::load(root.path()).unwrap().unwrap();
        assert_eq!(index.full_keys("npc", 1234), ["npc.kraken"]);
        assert_eq!(index.full_keys("npc", 5678), ["npc.cave_kraken"]);
        assert_eq!(index.full_keys("obj", 9012), ["obj.kraken_tentacle"]);
        assert!(index.full_keys("npc", 9012).is_empty());
    }

    #[test]
    fn content_toml_overrides_apply_in_name_order() {
        let root = tempdir().unwrap();
        fixture(root.path());
        // Base max npc id is 5678, so customs must exceed it.
        for module in ["content/a", "content/b"] {
            fs::create_dir_all(root.path().join(module).join("src/main/resources")).unwrap();
        }
        fs::write(
            root.path()
                .join("content/a/src/main/resources/gamevals.toml"),
            "[gamevals.npc]\ncustom_a = 9000\n",
        )
        .unwrap();
        fs::write(
            root.path()
                .join("content/b/src/main/resources/gamevals.toml"),
            "[gamevals.npc]\ncustom_b = 9001\n",
        )
        .unwrap();
        let index = ServerGameValIndex::load(root.path()).unwrap().unwrap();
        assert_eq!(index.full_keys("npc", 9000), ["npc.custom_a"]);
        assert_eq!(index.full_keys("npc", 9001), ["npc.custom_b"]);
    }

    #[test]
    fn generated_dat_does_not_raise_max_base_ids() {
        let root = tempdir().unwrap();
        fixture(root.path());
        write_dat(
            &root
                .path()
                .join(".data")
                .join("gamevals-binary")
                .join(GENERATED_DAT),
            &[("component", &["overlay:child=50000"])],
        );
        fs::create_dir_all(root.path().join("content/a")).unwrap();
        // 100 is within the generated component range but accepted: generated ids are not base.
        fs::write(
            root.path().join("content/a/gamevals.toml"),
            "[gamevals.component]\ncustom = 100\n",
        )
        .unwrap();
        let index = ServerGameValIndex::load(root.path()).unwrap().unwrap();
        assert_eq!(
            index.full_keys("component", 50000),
            ["component.overlay:child"]
        );
        assert_eq!(index.full_keys("component", 100), ["component.custom"]);
    }

    #[test]
    fn rejects_custom_values_within_base_range() {
        let root = tempdir().unwrap();
        fixture(root.path());
        fs::create_dir_all(root.path().join("content/a")).unwrap();
        fs::write(
            root.path().join("content/a/gamevals.toml"),
            "[gamevals.npc]\ncustom = 100\n",
        )
        .unwrap();
        assert!(ServerGameValIndex::load(root.path()).is_err());
    }

    #[test]
    fn unassigned_placeholders_yield_to_declared_values() {
        let root = tempdir().unwrap();
        fixture(root.path());
        fs::create_dir_all(root.path().join(".data").join("gamevals")).unwrap();
        fs::write(
            root.path().join(".data").join("gamevals").join("npc.rscm"),
            "placeholder = -1\n",
        )
        .unwrap();
        fs::create_dir_all(root.path().join("content/a")).unwrap();
        fs::write(
            root.path().join("content/a/gamevals.toml"),
            "[gamevals.npc]\nplaceholder = 9000\n",
        )
        .unwrap();
        let index = ServerGameValIndex::load(root.path()).unwrap().unwrap();
        assert_eq!(index.full_keys("npc", 9000), ["npc.placeholder"]);
    }

    #[test]
    fn rejects_conflicting_values_for_one_key() {
        let root = tempdir().unwrap();
        fixture(root.path());
        for module in ["content/a", "content/b"] {
            fs::create_dir_all(root.path().join(module)).unwrap();
        }
        fs::write(
            root.path().join("content/a/gamevals.toml"),
            "[gamevals.npc]\ncustom = 9000\n",
        )
        .unwrap();
        fs::write(
            root.path().join("content/b/gamevals.toml"),
            "[gamevals.npc]\ncustom = 9001\n",
        )
        .unwrap();
        assert!(ServerGameValIndex::load(root.path()).is_err());
    }

    #[test]
    fn ignores_generated_output_copies_and_unknown_toml_sections() {
        let root = tempdir().unwrap();
        fixture(root.path());
        fs::create_dir_all(root.path().join("content/a/build/resources/main")).unwrap();
        fs::write(
            root.path()
                .join("content/a/build/resources/main/gamevals.toml"),
            "[gamevals.npc]\nshould_ignore = 9999\n",
        )
        .unwrap();
        fs::create_dir_all(root.path().join("content/a/src")).unwrap();
        fs::write(
            root.path().join("content/a/src/gamevals.toml"),
            "[other]\nignored = 9999\n",
        )
        .unwrap();
        let index = ServerGameValIndex::load(root.path()).unwrap().unwrap();
        assert!(index.full_keys("npc", 9999).is_empty());
    }

    #[test]
    fn missing_dat_means_no_server_gamevals() {
        let root = tempdir().unwrap();
        assert!(ServerGameValIndex::load(root.path()).unwrap().is_none());
    }
}
