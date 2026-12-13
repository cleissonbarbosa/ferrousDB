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
//! a row:  row_id: u32, below LONG_ROW | payload
//! a key:  WHOLE_KEY: u8 | payload
//! ```
//!
//! What does not go in a short one, because it goes on in overflow pages or is
//! the row of a number that is too large, has `LONG_ROW` or `LONG_KEY` there,
//! and a wide cell after it. All the numbers are little-endian.

use super::*;

const WIDE_ROW: usize = 16;
const WIDE_KEY: usize = 8;
const SHORT_ROW: usize = 4;
const SHORT_KEY: usize = 1;
const LONG_ROW: u32 = 1 << 31;
const WHOLE_KEY: u8 = 0;
const LONG_KEY: u8 = 1;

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

/// The row of a cell of a leaf of a table.
#[inline]
pub(super) fn row_of(short: bool, cell: &[u8]) -> Result<(RowId, Payload<'_>)> {
    if !short {
        return wide_row(cell);
    }
    let (first, rest) = cell.split_first_chunk().ok_or_else(truncated)?;
    match number(first) {
        row_id @ 0..LONG_ROW => Ok((row_id.into(), Payload::all(rest))),
        _ => wide_row(rest),
    }
}

/// The key of a cell of a leaf of an index.
#[inline]
pub(super) fn key_of(short: bool, cell: &[u8]) -> Result<Payload<'_>> {
    if !short {
        return wide_key(cell);
    }
    match cell.split_first().ok_or_else(truncated)? {
        (&WHOLE_KEY, key) => Ok(Payload::all(key)),
        (&LONG_KEY, rest) => wide_key(rest),
        (other, _) => Err(StorageError::Corrupt(format!(
            "unknown form {other} of an index cell"
        ))),
    }
}

#[inline]
pub(super) fn row_at<'a>(page: &SlottedPageRef<'a>, index: usize) -> Result<(RowId, Payload<'a>)> {
    row_of(page.short_cells(), page.cell(index)?)
}

#[inline]
pub(super) fn key_at<'a>(page: &SlottedPageRef<'a>, index: usize) -> Result<Payload<'a>> {
    key_of(page.short_cells(), page.cell(index)?)
}

/// What comes before the payload in a cell.
pub(super) struct Header {
    bytes: [u8; SHORT_ROW + WIDE_ROW],
    from: usize,
    to: usize,
}

impl Header {
    /// A wide header, after `mark` if the cells of the page are short.
    fn wide(short: bool, mark: &[u8], row_id: &[u8], total_len: usize, overflow: PageId) -> Self {
        let mut bytes = [0; SHORT_ROW + WIDE_ROW];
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
        let mut bytes = [0; SHORT_ROW + WIDE_ROW];
        bytes[..mark.len()].copy_from_slice(mark);
        let (from, to) = (0, mark.len());
        Self { bytes, from, to }
    }

    /// That of a row of `total_len` bytes, which goes on in `overflow` if it is
    /// not all in the cell.
    #[inline]
    pub fn of_row(short: bool, row_id: RowId, total_len: usize, overflow: PageId) -> Self {
        let number = u32::try_from(row_id).ok().filter(|&id| id < LONG_ROW);
        if let (true, Some(number), NO_PAGE) = (short, number, overflow) {
            return Self::short(&number.to_le_bytes());
        }
        let (mark, row_id) = (LONG_ROW.to_le_bytes(), row_id.to_le_bytes());
        Self::wide(short, &mark, &row_id, total_len, overflow)
    }

    /// That of a key, as of a row.
    #[inline]
    pub fn of_key(short: bool, total_len: usize, overflow: PageId) -> Self {
        match short && overflow == NO_PAGE {
            true => Self::short(&[WHOLE_KEY]),
            false => Self::wide(short, &[LONG_KEY], &[], total_len, overflow),
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.from..self.to]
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
        let (first, rest) = cell.split_first_chunk()?;
        let (row_id, least) = match number(first) {
            row_id @ 0..LONG_ROW => (row_id.into(), SHORT_ROW),
            _ => (
                RowId::from_le_bytes(*rest.first_chunk()?),
                SHORT_ROW + WIDE_ROW,
            ),
        };
        (len >= least && cell.len() >= len).then_some(row_id < key)
    })
}

/// How many keys of a leaf of an index come before `key`, when it and they are
/// of a single number, as [`numbers_before`] has it.
#[inline]
pub(super) fn keys_before(page: &SlottedPageRef<'_>, key: &[u8]) -> Option<usize> {
    const SHORT: usize = SHORT_KEY + NUMBER_KEY;
    const WIDE: usize = WIDE_KEY + NUMBER_KEY;
    match page.short_cells() {
        true => numbers_before::<SHORT>(page, key, |header| header == [WHOLE_KEY]),
        false => numbers_before::<WIDE>(page, key, goes_on_nowhere),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cell_gives_back_what_it_was_made_of() {
        let ids = [0, 1, 300, (1 << 31) - 1, 1 << 31, 1 << 40, i64::MAX, -1];
        for short in [true, false] {
            for (id, overflow) in ids.into_iter().flat_map(|id| [(id, NO_PAGE), (id, 77)]) {
                let total_len = if overflow == NO_PAGE { 5 } else { 9000 };
                let header = Header::of_row(short, id, total_len, overflow);
                let cell = [header.as_slice(), b"hello"].concat();
                let (row_id, payload) = row_of(short, &cell).unwrap();
                assert_eq!((row_id, payload.inline), (id, &b"hello"[..]));
                assert_eq!((payload.total_len, payload.overflow), (total_len, overflow));
                let is_short = short && overflow == NO_PAGE && (0..1 << 31).contains(&id);
                let len = match (short, is_short) {
                    (_, true) => SHORT_ROW,
                    (true, _) => SHORT_ROW + WIDE_ROW,
                    (false, _) => WIDE_ROW,
                };
                assert_eq!(header.as_slice().len(), len);

                let header = Header::of_key(short, total_len, overflow);
                let cell = [header.as_slice(), b"hello"].concat();
                let payload = key_of(short, &cell).unwrap();
                assert_eq!(payload.inline, b"hello");
                assert_eq!((payload.total_len, payload.overflow), (total_len, overflow));
            }
        }
    }

    #[test]
    fn a_cell_that_is_cut_short_is_an_error() {
        for short in [true, false] {
            for overflow in [NO_PAGE, 77] {
                let row = Header::of_row(short, 1 << 40, 0, overflow);
                let key = Header::of_key(short, 0, overflow);
                for len in 0..row.as_slice().len() {
                    assert!(row_of(short, &row.as_slice()[..len]).is_err());
                }
                for len in 0..key.as_slice().len() {
                    assert!(key_of(short, &key.as_slice()[..len]).is_err());
                }
            }
        }
        assert!(key_of(true, &[2, 0, 0]).is_err());
    }
}
