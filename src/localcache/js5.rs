//! Reading a Jagex JS5 disk cache: `main_file_cache.idx*` sector indexes, the
//! `main_file_cache.dat2` sector chain, compressed containers, reference
//! tables, and multi-file groups.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;

const SECTOR_SIZE: u64 = 520;
const REFERENCE_INDEX: u8 = 255;

/// Bounds-checked big-endian reader over one decoded buffer.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    pub fn position(&self) -> usize {
        self.position
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.position
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        let end = self
            .position
            .checked_add(length)
            .filter(|end| *end <= self.data.len())
            .with_context(|| {
                format!(
                    "unexpected end of data reading {length} bytes at offset {}",
                    self.position
                )
            })?;
        let bytes = &self.data[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    pub fn peek(&self) -> Result<u8> {
        self.data
            .get(self.position)
            .copied()
            .with_context(|| format!("unexpected end of data at offset {}", self.position))
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn i8(&mut self) -> Result<i8> {
        Ok(self.u8()? as i8)
    }

    pub fn u16(&mut self) -> Result<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    pub fn i16(&mut self) -> Result<i16> {
        Ok(self.u16()? as i16)
    }

    pub fn u24(&mut self) -> Result<u32> {
        let bytes = self.take(3)?;
        Ok(u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]))
    }

    pub fn i32(&mut self) -> Result<i32> {
        let bytes = self.take(4)?;
        Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn i64(&mut self) -> Result<i64> {
        let bytes = self.take(8)?;
        let mut array = [0; 8];
        array.copy_from_slice(bytes);
        Ok(i64::from_be_bytes(array))
    }

    /// `u16` with `0xFFFF` meaning "none" (-1).
    pub fn u16_or_none(&mut self) -> Result<i32> {
        Ok(match self.u16()? {
            0xFFFF => -1,
            value => i32::from(value),
        })
    }

    /// Two bytes below `0x8000` on the first byte, otherwise a 31-bit int.
    pub fn big_smart(&mut self) -> Result<u32> {
        if self.peek()? & 0x80 == 0 {
            Ok(u32::from(self.u16()?))
        } else {
            Ok(self.i32()? as u32 & 0x7FFF_FFFF)
        }
    }

    /// [`Reader::big_smart`] with the two-byte `32767` meaning "none" (-1).
    pub fn big_smart_or_none(&mut self) -> Result<i32> {
        if self.peek()? & 0x80 == 0 {
            Ok(match self.u16()? {
                32767 => -1,
                value => i32::from(value),
            })
        } else {
            Ok(self.i32()? & 0x7FFF_FFFF)
        }
    }

    /// One byte below `0x80`, otherwise two bytes minus `0x8000`.
    pub fn short_smart(&mut self) -> Result<u16> {
        if self.peek()? < 0x80 {
            Ok(u16::from(self.u8()?))
        } else {
            Ok(self.u16()? - 0x8000)
        }
    }

    /// [`Reader::short_smart`] minus one, so a zero byte means "none" (-1).
    pub fn short_smart_minus_one(&mut self) -> Result<i32> {
        Ok(i32::from(self.short_smart()?) - 1)
    }

    /// Little-endian base-128 varint (low seven bits first).
    pub fn var_int(&mut self) -> Result<u32> {
        let mut value = 0u32;
        let mut shift = 0;
        loop {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
            if shift > 28 {
                bail!("varint too long at offset {}", self.position);
            }
        }
    }

    /// NUL-terminated cp1252 string.
    pub fn string(&mut self) -> Result<String> {
        let start = self.position;
        let end = self.data[start..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|length| start + length)
            .with_context(|| format!("unterminated string at offset {start}"))?;
        self.position = end + 1;
        Ok(self.data[start..end]
            .iter()
            .map(|byte| cp1252(*byte))
            .collect())
    }
}

/// Decodes one byte the way the client's string reader does: cp1252 for the
/// `0x80..0xA0` block (unmapped bytes become `?`), Latin-1 elsewhere.
fn cp1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20ac}', '?', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '?', '\u{017d}', '?', '?',
        '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}', '\u{0153}', '?', '\u{017e}', '\u{0178}',
    ];
    match byte {
        0x80..=0x9F => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// One group in a reference table and the ids of the files packed inside it.
#[derive(Debug, Clone)]
pub(crate) struct GroupEntry {
    pub id: u32,
    pub files: Vec<u32>,
}

/// An open disk cache.
pub(crate) struct Store {
    directory: PathBuf,
    data: File,
    indexes: HashMap<u8, Vec<u8>>,
}

impl Store {
    pub fn open(directory: &Path) -> Result<Self> {
        let data = File::open(directory.join("main_file_cache.dat2")).with_context(|| {
            format!("open {}", directory.join("main_file_cache.dat2").display())
        })?;
        Ok(Self {
            directory: directory.to_path_buf(),
            data,
            indexes: HashMap::new(),
        })
    }

    fn index(&mut self, index: u8) -> Result<&[u8]> {
        if !self.indexes.contains_key(&index) {
            let path = self.directory.join(format!("main_file_cache.idx{index}"));
            let bytes = if path.is_file() {
                fs::read(&path).with_context(|| format!("read {}", path.display()))?
            } else {
                Vec::new()
            };
            self.indexes.insert(index, bytes);
        }
        Ok(&self.indexes[&index])
    }

    /// The raw (still compressed) container for one group, or `None` when the
    /// index has no entry for it.
    pub fn read_raw(&mut self, index: u8, group: u32) -> Result<Option<Vec<u8>>> {
        let entry = group as usize * 6;
        let (size, mut sector) = {
            let table = self.index(index)?;
            let Some(bytes) = table.get(entry..entry + 6) else {
                return Ok(None);
            };
            let mut reader = Reader::new(bytes);
            (reader.u24()? as usize, reader.u24()?)
        };
        if size == 0 || sector == 0 {
            return Ok(None);
        }
        let extended = group > 0xFFFF;
        let header = if extended { 10 } else { 8 };
        let payload = SECTOR_SIZE as usize - header;
        let mut output = Vec::with_capacity(size);
        let mut buffer = [0u8; SECTOR_SIZE as usize];
        let mut chunk = 0u32;
        while output.len() < size {
            if sector == 0 {
                bail!("index {index} group {group}: sector chain ends early");
            }
            let length = (size - output.len()).min(payload);
            self.data
                .seek(SeekFrom::Start(u64::from(sector) * SECTOR_SIZE))
                .and_then(|_| self.data.read_exact(&mut buffer[..header + length]))
                .with_context(|| format!("index {index} group {group}: read sector {sector}"))?;
            let mut reader = Reader::new(&buffer[..header]);
            let (owner, part) = if extended {
                (reader.i32()? as u32, u32::from(reader.u16()?))
            } else {
                (u32::from(reader.u16()?), u32::from(reader.u16()?))
            };
            let next = reader.u24()?;
            let owner_index = reader.u8()?;
            if owner != group || part != chunk || owner_index != index {
                bail!(
                    "index {index} group {group}: sector {sector} belongs to index {owner_index} group {owner} chunk {part}"
                );
            }
            output.extend_from_slice(&buffer[header..header + length]);
            sector = next;
            chunk += 1;
        }
        Ok(Some(output))
    }

    /// One group's decompressed payload.
    pub fn read(&mut self, index: u8, group: u32) -> Result<Option<Vec<u8>>> {
        self.read_raw(index, group)?
            .map(|raw| {
                decompress(&raw).with_context(|| format!("decompress index {index} group {group}"))
            })
            .transpose()
    }

    /// Whether the cache holds a reference table for `index`.
    pub fn has_index(&mut self, index: u8) -> Result<bool> {
        Ok(self.read_raw(REFERENCE_INDEX, u32::from(index))?.is_some())
    }

    /// The groups (and their file ids) an index holds, in id order.
    pub fn groups(&mut self, index: u8) -> Result<Vec<GroupEntry>> {
        let data = self
            .read(REFERENCE_INDEX, u32::from(index))?
            .with_context(|| format!("cache has no reference table for index {index}"))?;
        parse_reference_table(&data).with_context(|| format!("reference table for index {index}"))
    }

    /// Every file of one group, keyed by file id.
    pub fn files(&mut self, index: u8, group: &GroupEntry) -> Result<Vec<(u32, Vec<u8>)>> {
        let Some(data) = self.read(index, group.id)? else {
            return Ok(Vec::new());
        };
        let contents = split_group(data, group.files.len())
            .with_context(|| format!("split index {index} group {}", group.id))?;
        Ok(group.files.iter().copied().zip(contents).collect())
    }
}

/// Unwraps a JS5 container: compression byte, length, optional decompressed
/// length, then the (possibly bzip2/gzip-compressed) payload.
pub(crate) fn decompress(container: &[u8]) -> Result<Vec<u8>> {
    let mut reader = Reader::new(container);
    let compression = reader.u8()?;
    let length = usize::try_from(reader.i32()?).context("negative container length")?;
    if compression == 0 {
        return Ok(reader.take(length)?.to_vec());
    }
    let expected = usize::try_from(reader.i32()?).context("negative decompressed length")?;
    let body = reader.take(length)?;
    let mut output = Vec::with_capacity(expected);
    match compression {
        1 => {
            // Jagex strips the `BZh1` stream header; restore it for the decoder.
            let stream = [b"BZh1".as_slice(), body].concat();
            bzip2::read::BzDecoder::new(stream.as_slice()).read_to_end(&mut output)?;
        }
        2 => {
            GzDecoder::new(body).read_to_end(&mut output)?;
        }
        other => bail!("unsupported container compression {other}"),
    }
    if output.len() != expected {
        bail!(
            "container decompressed to {} bytes, expected {expected}",
            output.len()
        );
    }
    Ok(output)
}

/// Parses a reference table (protocols 5-7), keeping group and file ids.
pub(crate) fn parse_reference_table(data: &[u8]) -> Result<Vec<GroupEntry>> {
    const NAMES: u8 = 0x1;
    const DIGESTS: u8 = 0x2;
    const LENGTHS: u8 = 0x4;
    const UNCOMPRESSED_CHECKSUMS: u8 = 0x8;

    let mut reader = Reader::new(data);
    let protocol = reader.u8()?;
    if !(5..=7).contains(&protocol) {
        bail!("unsupported reference table protocol {protocol}");
    }
    if protocol >= 6 {
        reader.i32()?;
    }
    let flags = reader.u8()?;
    let count = |reader: &mut Reader<'_>| -> Result<u32> {
        if protocol >= 7 {
            reader.big_smart()
        } else {
            Ok(u32::from(reader.u16()?))
        }
    };

    let group_count = count(&mut reader)? as usize;
    let mut groups = Vec::with_capacity(group_count);
    let mut id = 0u32;
    for _ in 0..group_count {
        id = id
            .checked_add(count(&mut reader)?)
            .context("group id overflow")?;
        groups.push(GroupEntry {
            id,
            files: Vec::new(),
        });
    }
    let mut skip = |bytes_per_group: usize| reader.take(group_count * bytes_per_group).map(drop);
    if flags & NAMES != 0 {
        skip(4)?;
    }
    skip(4)?; // checksums
    if flags & UNCOMPRESSED_CHECKSUMS != 0 {
        skip(4)?;
    }
    if flags & DIGESTS != 0 {
        skip(64)?;
    }
    if flags & LENGTHS != 0 {
        skip(8)?;
    }
    skip(4)?; // versions
    let file_counts = (0..group_count)
        .map(|_| count(&mut reader).map(|count| count as usize))
        .collect::<Result<Vec<_>>>()?;
    for (group, file_count) in groups.iter_mut().zip(&file_counts) {
        let mut file = 0u32;
        group.files.reserve(*file_count);
        for _ in 0..*file_count {
            file = file
                .checked_add(count(&mut reader)?)
                .context("file id overflow")?;
            group.files.push(file);
        }
    }
    Ok(groups)
}

/// Splits a multi-file group: the last byte counts chunks, preceded by one
/// cumulative size delta per file per chunk; chunk data is interleaved from
/// the start.
pub(crate) fn split_group(data: Vec<u8>, file_count: usize) -> Result<Vec<Vec<u8>>> {
    if file_count <= 1 {
        return Ok(vec![data]);
    }
    let chunks = usize::from(*data.last().context("empty group")?);
    let table_length = chunks * file_count * 4;
    let table_start = data
        .len()
        .checked_sub(1 + table_length)
        .context("group size table exceeds the group")?;
    let mut reader = Reader::new(&data[table_start..data.len() - 1]);
    let mut sizes = vec![vec![0usize; chunks]; file_count];
    for chunk in 0..chunks {
        let mut size = 0i64;
        for file_sizes in &mut sizes {
            size += i64::from(reader.i32()?);
            file_sizes[chunk] = usize::try_from(size).context("negative chunk size")?;
        }
    }
    let mut files = sizes
        .iter()
        .map(|chunk_sizes| Vec::with_capacity(chunk_sizes.iter().sum()))
        .collect::<Vec<_>>();
    let mut reader = Reader::new(&data[..table_start]);
    for chunk in 0..chunks {
        for (file, file_sizes) in files.iter_mut().zip(&sizes) {
            file.extend_from_slice(reader.take(file_sizes[chunk])?);
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{Compression, write::GzEncoder};

    use super::*;

    #[test]
    fn smarts_switch_width_on_the_high_bit() {
        let mut reader = Reader::new(&[0x7F, 0xFF, 0x80, 0x01, 0x00, 0x00, 0x05, 0x80, 0x05]);
        assert_eq!(reader.big_smart_or_none().unwrap(), -1);
        assert_eq!(reader.big_smart().unwrap(), 0x0001_0000);
        assert_eq!(reader.short_smart().unwrap(), 5);
        assert_eq!(reader.short_smart().unwrap(), 5);
        assert!(reader.u8().is_err());
    }

    #[test]
    fn strings_decode_cp1252_and_require_a_terminator() {
        let mut reader = Reader::new(&[b'A', 0x80, 0xE9, 0, b'B']);
        assert_eq!(reader.string().unwrap(), "A\u{20ac}\u{e9}");
        assert!(reader.string().is_err());
    }

    #[test]
    fn gzip_containers_round_trip_and_check_their_length() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"payload").unwrap();
        let body = encoder.finish().unwrap();
        let mut container = vec![2];
        container.extend((body.len() as i32).to_be_bytes());
        container.extend(7i32.to_be_bytes());
        container.extend(&body);
        assert_eq!(decompress(&container).unwrap(), b"payload");

        let last = container.len() - body.len() - 1;
        container[last] = 9;
        assert!(decompress(&container).is_err());
    }

    #[test]
    fn reference_tables_accumulate_group_and_file_id_deltas() {
        // Protocol 7, no flags, two groups (ids 1 and 4) holding files {0, 2} and {7}.
        let mut table = vec![7, 0, 0, 0, 1, 0];
        table.extend([0, 2, 0, 1, 0, 3]);
        table.extend([0; 8]); // checksums
        table.extend([0; 8]); // versions
        table.extend([0, 2, 0, 1]); // file counts
        table.extend([0, 0, 0, 2, 0, 7]); // file id deltas
        let groups = parse_reference_table(&table).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!((groups[0].id, groups[0].files.clone()), (1, vec![0, 2]));
        assert_eq!((groups[1].id, groups[1].files.clone()), (4, vec![7]));
    }

    #[test]
    fn groups_split_interleaved_chunks_per_file() {
        // Two files over two chunks: file 0 = "ab" + "c", file 1 = "d" + "ef".
        let mut data = b"abdcef".to_vec();
        for delta in [2i32, -1, 1, 1] {
            data.extend(delta.to_be_bytes());
        }
        data.push(2);
        let files = split_group(data, 2).unwrap();
        assert_eq!(files, vec![b"abc".to_vec(), b"def".to_vec()]);
    }
}
