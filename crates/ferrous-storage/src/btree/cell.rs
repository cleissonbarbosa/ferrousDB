//! The cells of the leaves of both trees, which have one of two forms. The page
//! says which ([`SlottedPageRef::short_cells`]), and all of its cells have it.
//!
//! Wide, as they all were at first:
//!
//! ```text
//! a row:  row_id: i64 | total_len: u32 | overflow: PageId | payload
//! a key:                total_len: u32 | overflow: PageId | payload
//! ```
//!
//! Short, with no more than what is needed where the payload is all there:
//!
//! ```text
//! a row:  row_id, in 2 to 4 bytes | payload
//! a key:  WHOLE_KEY: u8 | payload
//! a key:  SMALL_KEY: u8 | value: u32 | row_id: u32
//! ```
//!
//! The bits that the number of a row starts with say how long it is: `0`, 2
//! bytes, `10`, 3, and `110`, 4, with 15, 22 and 29 bits left for it.
//!
//! The small key is one of an ascending index of one column whose value is an
//! integer, where it and the number of the row are from 0 to `u32::MAX`, as
//! most are: 8 bytes of the 17 that it has, and in the same order.
//!
//! What does not go in a short one, because it goes on in overflow pages or is
//! the row of a number that is too large, has `LONG_ROW` or `LONG_KEY` there,
//! and a wide cell after it. The numbers of a short cell are big-endian, and
//! those of a wide one little-endian.

use super::*;
use crate::record::KEY_INT;

const WIDE_ROW: usize = 16;
const WIDE_KEY: usize = 8;
const SHORT_KEY: usize = 1;
const LONG_ROW: u8 = 0xFF;
const WHOLE_KEY: u8 = 0;
const LONG_KEY: u8 = 1;
const SMALL_KEY: u8 = 2;
const SMALL: usize = SHORT_KEY + 8;

/// The payload of a cell: all of it, or what comes before `overflow`.
#[derive(Clone, Copy)]
pub(super) struct Payload<'a> {
    pub inline: &'a [u8],
    pub total_len: usize,
    pub overflow: PageId,
}

impl<'a> Payload<'a> {
    fn all(inline: &'a [u8]) -> Self {
        Self {
            inline,
            total_len: inline.len(),
            overflow: NO_PAGE,
        }
    }

    /// The payload, if it is all in the cell.
    #[inline]
    pub fn whole(&self) -> Result<Option<&'a [u8]>> {
        if self.overflow != NO_PAGE {
            return Ok(None);
        }
        match self.inline.len() == self.total_len {
            true => Ok(Some(self.inline)),
            false => Err(StorageError::Corrupt("inline cell length mismatch".into())),
        }
    }

    /// Puts the payload in `out`, with what it has in overflow pages.
    pub fn read_into<R: PageReader>(&self, reader: &R, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        if let Some(whole) = self.whole()? {
            out.extend_from_slice(whole);
            return Ok(());
        }
        out.reserve(self.total_len.min(MOST_AT_ONCE));
        out.extend_from_slice(self.inline);
        read_overflow_chain(reader, self.overflow, self.total_len, out)
    }

    /// Gives the payload to `read`, where it is if it is all in the cell.
    #[inline]
    pub fn lend<R: PageReader, T>(self, reader: &R, read: impl FnOnce(&[u8]) -> T) -> Result<T> {
        Ok(match self.whole()? {
            Some(whole) => read(whole),
            None => read(&self.read(reader)?),
        })
    }

    pub fn read<R: PageReader>(&self, reader: &R) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.read_into(reader, &mut out)?;
        Ok(out)
    }
}

/// No more than this is taken for a payload on the word of its cell alone.
const MOST_AT_ONCE: usize = 1 << 20;

#[inline]
fn number(bytes: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*bytes)
}

#[cold]
fn truncated() -> StorageError {
    StorageError::Corrupt("truncated leaf cell".into())
}

#[inline]
fn wide_key(cell: &[u8]) -> Result<Payload<'_>> {
    let parts = cell.split_first_chunk().and_then(|(total_len, rest)| {
        let (overflow, inline) = rest.split_first_chunk()?;
        Some((total_len, overflow, inline))
    });
    let (total_len, overflow, inline) = parts.ok_or_else(truncated)?;
    Ok(Payload {
        inline,
        total_len: number(total_len) as usize,
        overflow: number(overflow),
    })
}

#[inline]
fn wide_row(cell: &[u8]) -> Result<(RowId, Payload<'_>)> {
    let (row_id, rest) = cell.split_first_chunk().ok_or_else(truncated)?;
    Ok((RowId::from_le_bytes(*row_id), wide_key(rest)?))
}

/// The number of the row of a short cell, and how many bytes it takes: what is
/// after them is the payload, or a wide cell if the first is `LONG_ROW`.
#[inline]
fn short_row_id(cell: &[u8]) -> Option<(RowId, usize)> {
    Some(match *cell.first()? {
        0..0x80 => (u16::from_be_bytes(*cell.first_chunk()?).into(), 2),
        first @ 0x80..0xC0 => {
            let &[_, b, c] = cell.first_chunk()?;
            (u32::from_be_bytes([0, first & 0x3F, b, c]).into(), 3)
        }
        first @ 0xC0..0xE0 => {
            let &[_, b, c, d] = cell.first_chunk()?;
            (u32::from_be_bytes([first & 0x1F, b, c, d]).into(), 4)
        }
        LONG_ROW => {
            let wide = cell.get(1..)?.first_chunk()?;
            (RowId::from_le_bytes(*wide), 1)
        }
        _ => return None,
    })
}

/// The row of a cell of a leaf of a table.
#[inline]
pub(super) fn row_of(short: bool, cell: &[u8]) -> Result<(RowId, Payload<'_>)> {
    if !short {
        return wide_row(cell);
    }
    let (row_id, len) = short_row_id(cell).ok_or_else(truncated)?;
    match cell.split_at(len) {
        (&[LONG_ROW], wide) => wide_row(wide),
        (_, payload) => Ok((row_id, Payload::all(payload))),
    }
}

/// The key of a cell of a leaf of an index: lent from the page, or made again
/// of what the cell has of it.
#[derive(Clone, Copy)]
pub(super) enum Entry<'a> {
    Stored(Payload<'a>),
    Small([u8; NUMBER_KEY]),
}

impl<'a> Entry<'a> {
    /// The key, if it does not go on in overflow pages.
    #[inline]
    pub fn whole(&self) -> Result<Option<&[u8]>> {
        match self {
            Self::Stored(payload) => payload.whole(),
            Self::Small(key) => Ok(Some(key)),
        }
    }

    /// What the cell has of the key.
    #[inline]
    pub fn inline(&self) -> &[u8] {
        match self {
            Self::Stored(payload) => payload.inline,
            Self::Small(key) => key,
        }
    }

    /// Where the rest of the key is, or `NO_PAGE`.
    #[inline]
    pub fn overflow(&self) -> PageId {
        match self {
            Self::Stored(payload) => payload.overflow,
            Self::Small(_) => NO_PAGE,
        }
    }

    pub fn read<R: PageReader>(&self, reader: &R) -> Result<Vec<u8>> {
        match self {
            Self::Stored(payload) => payload.read(reader),
            Self::Small(key) => Ok(key.to_vec()),
        }
    }

    /// The key, lent from the page if it is there as it is, and from `out`,
    /// where it is put, if not.
    #[inline]
    pub fn lend<'b, R: PageReader>(&self, reader: &R, out: &'b mut Vec<u8>) -> Result<&'b [u8]>
    where
        'a: 'b,
    {
        match self {
            Self::Stored(payload) => match payload.whole()? {
                Some(whole) => return Ok(whole),
                None => payload.read_into(reader, out)?,
            },
            Self::Small(key) => {
                out.clear();
                out.extend_from_slice(key);
            }
        }
        Ok(out)
    }
}

/// What a number from 0 on has before it in a key, where those below 0 are
/// before it.
const FROM_ZERO: u64 = 1 << 63;

/// What a small cell has of `key`, if it can have it.
#[inline]
fn small_of(key: &[u8]) -> Option<[u8; 8]> {
    let (tag, numbers) = numbers_of(key)?;
    let (value, row_id) = ((numbers >> 64) as u64, numbers as u64);
    let small = |number: u64| u32::try_from(number ^ FROM_ZERO).ok();
    let both = u64::from(small(value)?) << 32 | u64::from(small(row_id)?);
    (tag == KEY_INT).then(|| both.to_be_bytes())
}

/// The numbers of the key of a small cell, as [`numbers_of`] has them.
#[inline]
fn numbers_of_small(small: &[u8; 8]) -> u128 {
    let both = u64::from_be_bytes(*small);
    let (value, row_id) = (both >> 32, both & u64::from(u32::MAX));
    u128::from(FROM_ZERO | value) << 64 | u128::from(FROM_ZERO | row_id)
}

/// The key of a cell of a leaf of an index.
#[inline]
pub(super) fn key_of(short: bool, cell: &[u8]) -> Result<Entry<'_>> {
    if !short {
        return wide_key(cell).map(Entry::Stored);
    }
    let (mark, rest) = cell.split_first().ok_or_else(truncated)?;
    match *mark {
        WHOLE_KEY => Ok(Entry::Stored(Payload::all(rest))),
        SMALL_KEY => {
            let small = rest.try_into().map_err(|_| truncated())?;
            let mut key = [KEY_INT; NUMBER_KEY];
            key[1..].copy_from_slice(&numbers_of_small(small).to_be_bytes());
            Ok(Entry::Small(key))
        }
        LONG_KEY => wide_key(rest).map(Entry::Stored),
        other => Err(StorageError::Corrupt(format!(
            "unknown form {other} of an index cell"
        ))),
    }
}

#[inline]
pub(super) fn row_at<'a>(page: &SlottedPageRef<'a>, index: usize) -> Result<(RowId, Payload<'a>)> {
    row_of(page.short_cells(), page.cell(index)?)
}

#[inline]
pub(super) fn key_at<'a>(page: &SlottedPageRef<'a>, index: usize) -> Result<Entry<'a>> {
    key_of(page.short_cells(), page.cell(index)?)
}

/// What comes before the payload in a cell.
pub(super) struct Header {
    bytes: [u8; 1 + WIDE_ROW],
    from: usize,
    to: usize,
}

impl Header {
    /// A wide header, after `mark` if the cells of the page are short.
    fn wide(short: bool, mark: &[u8], row_id: &[u8], total_len: usize, overflow: PageId) -> Self {
        let mut bytes = [0; 1 + WIDE_ROW];
        let mut to = 0;
        let total_len = (total_len as u32).to_le_bytes();
        for part in [mark, row_id, &total_len, &overflow.to_le_bytes()] {
            bytes[to..to + part.len()].copy_from_slice(part);
            to += part.len();
        }
        let from = if short { 0 } else { mark.len() };
        Self { bytes, from, to }
    }

    fn short(mark: &[u8]) -> Self {
        let mut bytes = [0; 1 + WIDE_ROW];
        bytes[..mark.len()].copy_from_slice(mark);
        let (from, to) = (0, mark.len());
        Self { bytes, from, to }
    }

    /// That of a row of `total_len` bytes, which goes on in `overflow` if it is
    /// not all in the cell.
    #[inline]
    pub fn of_row(short: bool, row_id: RowId, total_len: usize, overflow: PageId) -> Self {
        if short && overflow == NO_PAGE {
            let with = |length: u32| (length | row_id as u32).to_be_bytes();
            match row_id {
                0..0x8000 => return Self::short(&with(0)[2..]),
                0x8000..0x40_0000 => return Self::short(&with(0x80_0000)[1..]),
                0x40_0000..0x2000_0000 => return Self::short(&with(0xC000_0000)),
                _ => {}
            }
        }
        let row_id = row_id.to_le_bytes();
        Self::wide(short, &[LONG_ROW], &row_id, total_len, overflow)
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.from..self.to]
    }
}

/// A cell for a key: what is made for it, and after that what it has of the
/// key as it is.
pub(super) struct KeyCell<'k> {
    made: Header,
    rest: &'k [u8],
}

impl<'k> KeyCell<'k> {
    /// That of a key that is all in the cell.
    #[inline]
    pub fn whole(short: bool, key: &'k [u8]) -> Self {
        if !short {
            return Self::cut(short, key, key.len(), NO_PAGE);
        }
        let Some(small) = small_of(key) else {
            let made = Header::short(&[WHOLE_KEY]);
            return Self { made, rest: key };
        };
        let mut cell = [SMALL_KEY; SMALL];
        cell[SHORT_KEY..].copy_from_slice(&small);
        Self {
            made: Header::short(&cell),
            rest: &[],
        }
    }

    /// That of a key of `total_len` bytes that starts with `rest`, and goes on
    /// in `overflow`.
    pub fn cut(short: bool, rest: &'k [u8], total_len: usize, overflow: PageId) -> Self {
        let made = Header::wide(short, &[LONG_KEY], &[], total_len, overflow);
        Self { made, rest }
    }

    #[inline]
    pub fn parts(&self) -> [&[u8]; 2] {
        [self.made.as_slice(), self.rest]
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.made.as_slice().len() + self.rest.len()
    }
}

/// How many rows of a leaf of a table are below `key`. `None` if some cell is
/// not as it should be, for who reads them one by one to say what is wrong.
#[inline]
pub(super) fn rows_before(page: &SlottedPageRef<'_>, key: RowId) -> Option<usize> {
    if !page.short_cells() {
        return row_ids_before(page, WIDE_ROW, 0, key);
    }
    count_before(page, |slot| {
        let (len, cell) = page.cell_at(slot)?;
        let (row_id, least) = match short_row_id(cell)? {
            (row_id, 1) => (row_id, 1 + WIDE_ROW),
            short => short,
        };
        (len >= least && cell.len() >= len).then_some(row_id < key)
    })
}

/// How many keys of a leaf of an index come before `key`, when it and they are
/// of a single number, as [`numbers_before`] has it.
#[inline]
pub(super) fn keys_before(page: &SlottedPageRef<'_>, key: &[u8]) -> Option<usize> {
    const WHOLE: usize = SHORT_KEY + NUMBER_KEY;
    const WIDE: usize = WIDE_KEY + NUMBER_KEY;
    if !page.short_cells() {
        return numbers_before::<WIDE>(page, key, goes_on_nowhere);
    }
    let (tag, wanted) = first_of(key)?;
    count_before(page, |slot| {
        let (len, cell) = page.cell_at(slot)?;
        let (mark, rest) = cell.split_first()?;
        let (of, numbers) = match (*mark, len) {
            (SMALL_KEY, SMALL) => (KEY_INT, numbers_of_small(rest.first_chunk()?)),
            (WHOLE_KEY, WHOLE) => numbers_of(rest.get(..NUMBER_KEY)?)?,
            _ => return None,
        };
        (of == tag).then_some(numbers < wanted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{encode_index_entry, StorageValue};

    /// Numbers of rows on both sides of where a cell has to be longer.
    const IDS: [RowId; 14] = [
        i64::MIN,
        -1,
        0,
        1,
        255,
        0x7FFF,
        0x8000,
        0x3F_FFFF,
        0x40_0000,
        0x1FFF_FFFF,
        0x2000_0000,
        1 << 32,
        1 << 40,
        i64::MAX,
    ];

    #[test]
    fn rows_are_found_among_cells_of_every_length() {
        for (short, overflow) in [(true, NO_PAGE), (true, 77), (false, 77)] {
            let mut data = vec![0; 4096];
            let mut page = SlottedPageMut::init(&mut data, PageKind::TableLeaf);
            page.set_short_cells(short);
            for (i, id) in IDS.into_iter().enumerate() {
                let header = Header::of_row(short, id, 5, overflow);
                let cell = [header.as_slice(), b"hello"].concat();
                page.insert_cell(i, &cell).unwrap();
            }
            for id in IDS.into_iter().flat_map(|id| [id.saturating_sub(1), id]) {
                let before = IDS.partition_point(|&other| other < id);
                assert_eq!(rows_before(&page.as_ref(), id), Some(before));
            }
        }
    }

    #[test]
    fn a_cell_gives_back_what_it_was_made_of() {
        for short in [true, false] {
            for (id, overflow) in IDS.into_iter().flat_map(|id| [(id, NO_PAGE), (id, 77)]) {
                let total_len = if overflow == NO_PAGE { 5 } else { 9000 };
                let header = Header::of_row(short, id, total_len, overflow);
                let cell = [header.as_slice(), b"hello"].concat();
                let (row_id, payload) = row_of(short, &cell).unwrap();
                assert_eq!((row_id, payload.inline), (id, &b"hello"[..]));
                assert_eq!((payload.total_len, payload.overflow), (total_len, overflow));
                let len = match (short, id, overflow) {
                    (false, ..) => WIDE_ROW,
                    (true, 0..0x8000, NO_PAGE) => 2,
                    (true, 0x8000..0x40_0000, NO_PAGE) => 3,
                    (true, 0x40_0000..0x2000_0000, NO_PAGE) => 4,
                    _ => 1 + WIDE_ROW,
                };
                assert_eq!(header.as_slice().len(), len);

                let made = match overflow {
                    NO_PAGE => KeyCell::whole(short, b"hello"),
                    _ => KeyCell::cut(short, b"hello", total_len, overflow),
                };
                let cell = made.parts().concat();
                assert_eq!(cell.len(), made.len());
                let Entry::Stored(payload) = key_of(short, &cell).unwrap() else {
                    panic!("a key of text is kept as it is");
                };
                assert_eq!(payload.inline, b"hello");
                assert_eq!((payload.total_len, payload.overflow), (total_len, overflow));
            }
        }
    }

    /// Keys of one number, of every type there is, on both sides of where a
    /// cell stops being small.
    fn keys_of_numbers() -> Vec<Vec<u8>> {
        let edges = [0, 1, 255, 256, (1 << 32) - 1, 1 << 32, i64::MAX, i64::MIN];
        let numbers: Vec<i64> = edges.into_iter().flat_map(|n| [n, !n]).collect();
        let mut keys = Vec::new();
        for (&value, &row_id) in numbers
            .iter()
            .flat_map(|n| numbers.iter().map(move |r| (n, r)))
        {
            let (int, real) = (
                StorageValue::Integer(value),
                StorageValue::Real(value as f64),
            );
            keys.push(encode_index_entry(&[(&int, false)], row_id));
            keys.push(encode_index_entry(&[(&int, true)], row_id));
            keys.push(encode_index_entry(&[(&real, false)], row_id));
        }
        keys.sort();
        keys.dedup();
        keys
    }

    #[test]
    fn a_small_cell_has_the_whole_key() {
        let mut small = 0;
        for key in keys_of_numbers() {
            for short in [true, false] {
                let made = KeyCell::whole(short, &key);
                let cell = made.parts().concat();
                assert_eq!(cell.len(), made.len());
                let entry = key_of(short, &cell).unwrap();
                assert_eq!(entry.whole().unwrap(), Some(&key[..]));
                assert_eq!((entry.inline(), entry.overflow()), (&key[..], NO_PAGE));
                small += usize::from(cell.len() == SMALL);
                assert_eq!(cell.len() == SMALL, matches!(entry, Entry::Small(_)));
            }
        }
        // Those from 0 to `u32::MAX`, in an ascending index: 5 values and as
        // many rows.
        assert_eq!(small, 25);
    }

    #[test]
    fn keys_are_found_among_cells_of_both_forms() {
        let keys = keys_of_numbers();
        for tag in [KEY_INT, !KEY_INT, 0x40] {
            let keys: Vec<&Vec<u8>> = keys.iter().filter(|key| key[0] == tag).collect();
            assert!(keys.len() > 100);
            for short in [true, false] {
                for some in keys.chunks(90) {
                    let mut data = vec![0; 4096];
                    let mut page = SlottedPageMut::init(&mut data, PageKind::IndexLeaf);
                    page.set_short_cells(short);
                    for (i, key) in some.iter().enumerate() {
                        let cell = KeyCell::whole(short, key).parts().concat();
                        page.insert_cell(i, &cell).unwrap();
                    }
                    for key in &keys {
                        let before = some.partition_point(|other| other < key);
                        assert_eq!(keys_before(&page.as_ref(), key), Some(before));
                    }
                }
            }
        }
    }

    #[test]
    fn a_cell_that_is_cut_short_is_an_error() {
        for short in [true, false] {
            for overflow in [NO_PAGE, 77] {
                for id in IDS {
                    let row = Header::of_row(short, id, 0, overflow);
                    for len in 0..row.as_slice().len() {
                        assert!(row_of(short, &row.as_slice()[..len]).is_err());
                    }
                }
                let key = KeyCell::cut(short, &[], 0, overflow);
                for len in 0..key.len() {
                    assert!(key_of(short, &key.parts()[0][..len]).is_err());
                }
            }
        }
        for len in (0..20).filter(|&len| len != SMALL) {
            assert!(key_of(true, &[SMALL_KEY; 20][..len]).is_err());
        }
        assert!(key_of(true, &[3; SMALL]).is_err());
        assert!(row_of(true, &[0xE0; 30]).is_err());
    }
}
