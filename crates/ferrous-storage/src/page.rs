//! Format v2 binary page layouts.
//!
//! All fixed-size integers are little-endian.
//!
//! - **Page 0 ([`DbHeader`])**: magic, version 2, page size (default 4096),
//!   total allocated pages, freelist trunk head, catalog root page, schema
//!   cookie, next object id, change counter, and header CRC-32C.
//! - **Data Pages (`PageId >= 1`)**: 16-byte common header ending with a
//!   CRC-32C over `(page_id || page_bytes_with_zeroed_checksum)`:
//!   - [`PageKind::TableLeaf`] / [`PageKind::TableInterior`] /
//!     [`PageKind::IndexLeaf`] / [`PageKind::IndexInterior`]: slotted-page
//!     layout with 2-byte cell offset directory growing downward and cell
//!     payloads growing upward. The second byte of the header of a
//!     leaf says which of two forms its cells have.
//!   - [`PageKind::Overflow`]: linked chain for large row payloads/BLOBs.
//!   - [`PageKind::FreelistTrunk`]: linked list of recycled page IDs.

use crate::{
    checksum::{crc32c, crc32c_update, Skip},
    error::{Result, StorageError},
};

/// File magic bytes (shared prefix with v1 for unambiguous identification).
pub const MAGIC: [u8; 8] = *b"\x89FeDB\r\n\x1a";
/// Current paged format version.
pub const FORMAT_VERSION: u32 = 2;
/// The flag of [`DbHeader::flags`] of a database whose leaves have short cells
/// ([`SlottedPageRef::short_cells`]). One made before there were any does not
/// have it, and never gets such a leaf: the version that made it still reads it.
/// Bit 0 was of a first form of those cells, which no release has.
pub const SHORT_CELLS: u16 = 2;
/// Default page size in bytes (4 KiB).
pub const DEFAULT_PAGE_SIZE: usize = 4096;
/// Minimum valid page size.
pub const MIN_PAGE_SIZE: usize = 512;
/// Maximum valid page size.
pub const MAX_PAGE_SIZE: usize = 65536;

/// Size of the common page header on every data page (`PageId >= 1`).
pub const PAGE_HEADER_SIZE: usize = 16;
/// Offset of the 4-byte CRC-32C field inside the common page header.
const CHECKSUM_OFFSET: usize = 12;
/// What [`DbHeader::encode`] writes of a page. The rest is zeros.
const HEADER_SIZE: usize = 48;

/// Unique 0-based page identifier within a database file.
/// Page 0 is always the [`DbHeader`]; `0` also serves as a null pointer
/// wherever a sibling/child/overflow/freelist `PageId` is optional.
pub type PageId = u32;

/// Sentinel representing "no page".
pub const NO_PAGE: PageId = 0;

/// Database header stored in Page 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbHeader {
    pub page_size: u16,
    pub flags: u16,
    pub total_pages: u32,
    pub freelist_head: PageId,
    pub catalog_root: PageId,
    pub schema_cookie: u32,
    pub next_object_id: u64,
    pub change_counter: u32,
}

impl DbHeader {
    /// Creates a header for a brand-new database whose catalog root is Page 1.
    pub fn new(page_size: u16) -> Self {
        Self {
            page_size,
            flags: SHORT_CELLS,
            total_pages: 2, // Page 0 (header) + Page 1 (catalog root)
            freelist_head: NO_PAGE,
            catalog_root: 1,
            schema_cookie: 1,
            next_object_id: 1,
            change_counter: 1,
        }
    }

    /// Serializes this header into a full page buffer (`page_size` bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = vec![0u8; self.page_size as usize];
        self.encode_into(&mut buf);
        buf
    }

    /// Serializes this header into an existing page buffer (at least 48 bytes).
    pub fn encode_into(&self, buf: &mut [u8]) {
        buf.fill(0);
        buf[0..8].copy_from_slice(&MAGIC);
        buf[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        buf[12..14].copy_from_slice(&self.page_size.to_le_bytes());
        buf[14..16].copy_from_slice(&self.flags.to_le_bytes());
        buf[16..20].copy_from_slice(&self.total_pages.to_le_bytes());
        buf[20..24].copy_from_slice(&self.freelist_head.to_le_bytes());
        buf[24..28].copy_from_slice(&self.catalog_root.to_le_bytes());
        buf[28..32].copy_from_slice(&self.schema_cookie.to_le_bytes());
        buf[32..40].copy_from_slice(&self.next_object_id.to_le_bytes());
        buf[40..44].copy_from_slice(&self.change_counter.to_le_bytes());
        let crc = crc32c(&buf[0..44]);
        buf[44..HEADER_SIZE].copy_from_slice(&crc.to_le_bytes());
    }

    /// Decodes and validates a Page 0 header buffer.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < 48 {
            return Err(StorageError::NotADatabase);
        }
        if buf[0..8] != MAGIC {
            return Err(StorageError::NotADatabase);
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version != FORMAT_VERSION {
            return Err(StorageError::UnsupportedVersion {
                found: version,
                supported: FORMAT_VERSION,
            });
        }
        let stored_crc = u32::from_le_bytes(buf[44..48].try_into().unwrap());
        let actual_crc = crc32c(&buf[0..44]);
        if stored_crc != actual_crc {
            return Err(StorageError::Corrupt(format!(
                "database header checksum mismatch (stored {stored_crc:#010x}, actual {actual_crc:#010x})"
            )));
        }
        let page_size = u16::from_le_bytes(buf[12..14].try_into().unwrap());
        let ps = page_size as usize;
        if !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&ps) || !ps.is_power_of_two() {
            return Err(StorageError::Corrupt(format!(
                "invalid page size {page_size}"
            )));
        }
        let flags = u16::from_le_bytes(buf[14..16].try_into().unwrap());
        if flags & !SHORT_CELLS != 0 {
            return Err(StorageError::Corrupt(format!(
                "unsupported header flags {flags:#06x}"
            )));
        }
        let total_pages = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        let freelist_head = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        let catalog_root = u32::from_le_bytes(buf[24..28].try_into().unwrap());
        let schema_cookie = u32::from_le_bytes(buf[28..32].try_into().unwrap());
        let next_object_id = u64::from_le_bytes(buf[32..40].try_into().unwrap());
        let change_counter = u32::from_le_bytes(buf[40..44].try_into().unwrap());
        if total_pages < 2 || catalog_root == NO_PAGE || catalog_root >= total_pages {
            return Err(StorageError::Corrupt(format!(
                "invalid header page geometry (total_pages={total_pages}, catalog_root={catalog_root})"
            )));
        }
        if buf.len() >= ps && buf[48..ps].iter().any(|&b| b != 0) {
            return Err(StorageError::Corrupt(
                "non-zero reserved bytes in page 0 header".into(),
            ));
        }
        Ok(Self {
            page_size,
            flags,
            total_pages,
            freelist_head,
            catalog_root,
            schema_cookie,
            next_object_id,
            change_counter,
        })
    }
}

/// Logical type of a data page (`PageId >= 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PageKind {
    TableLeaf = 1,
    TableInterior = 2,
    IndexLeaf = 3,
    IndexInterior = 4,
    Overflow = 5,
    FreelistTrunk = 6,
}

impl PageKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::TableLeaf),
            2 => Ok(Self::TableInterior),
            3 => Ok(Self::IndexLeaf),
            4 => Ok(Self::IndexInterior),
            5 => Ok(Self::Overflow),
            6 => Ok(Self::FreelistTrunk),
            other => Err(StorageError::Corrupt(format!("unknown page kind {other}"))),
        }
    }
}

/// Computes the CRC-32C of a data page buffer bound to `page_id`.
pub fn compute_page_checksum(page_id: PageId, data: &[u8]) -> u32 {
    let mut crc = crc32c(&page_id.to_le_bytes());
    crc = crc32c_update(crc, &data[..CHECKSUM_OFFSET]);
    crc = crc32c_update(crc, &[0u8; 4]);
    crc = crc32c_update(crc, &data[CHECKSUM_OFFSET + 4..]);
    crc
}

/// Goes on over pages whose checksums are known, with a checksum of something
/// else that they are part of, and does not go over their bytes again.
#[derive(Debug, Clone)]
pub(crate) struct KnownPages {
    whole: Skip,
    /// From the checksum of a page on.
    from_checksum: Skip,
    /// What a header page has after the header, which is zeros.
    after_header: Skip,
}

impl KnownPages {
    pub(crate) fn of_size(page_size: usize) -> Self {
        Self {
            whole: Skip::over(page_size),
            from_checksum: Skip::over(page_size - CHECKSUM_OFFSET),
            after_header: Skip::over(page_size - HEADER_SIZE),
        }
    }

    /// The difference of two checksums after both go on over the same page.
    #[inline]
    pub(crate) fn over(&self, difference: u32) -> u32 {
        self.whole.apply(difference)
    }

    /// `crc32c_update(prev, data)`, where `data` is page `page_id` with its
    /// checksum, as [`stamp_page_checksum`] leaves it and
    /// [`verify_page_checksum`] checks it, or a header that
    /// [`DbHeader::encode`] made.
    #[inline]
    pub(crate) fn update(&self, prev: u32, page_id: PageId, data: &[u8]) -> u32 {
        let crc = if page_id == 0 {
            // Zeros change a state as they change a difference.
            !self
                .after_header
                .apply(!crc32c_update(prev, &data[..HEADER_SIZE]))
        } else {
            // The checksum of the page goes over its number first, and over
            // zeros where the checksum is.
            let stored = &data[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4];
            let stored = u32::from_le_bytes(stored.try_into().expect("four bytes"));
            let number = crc32c(&page_id.to_le_bytes());
            stored ^ self.whole.apply(number ^ prev) ^ self.from_checksum.apply(stored)
        };
        debug_assert_eq!(crc, crc32c_update(prev, data), "page {page_id}");
        crc
    }
}

/// Writes the page CRC-32C into bytes `12..16` of `data`.
pub fn stamp_page_checksum(page_id: PageId, data: &mut [u8]) {
    let crc = compute_page_checksum(page_id, data);
    data[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
}

/// Verifies the CRC-32C stored in bytes `12..16` of `data`.
pub fn verify_page_checksum(page_id: PageId, data: &[u8]) -> Result<()> {
    if data.len() < PAGE_HEADER_SIZE {
        return Err(StorageError::Corrupt("page shorter than header".into()));
    }
    let stored = u32::from_le_bytes(
        data[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    let actual = compute_page_checksum(page_id, data);
    if stored != actual {
        return Err(StorageError::Corrupt(format!(
            "page {page_id} checksum mismatch (stored {stored:#010x}, actual {actual:#010x})"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SlottedPage (B+Tree Leaf & Interior Pages)
// ---------------------------------------------------------------------------

/// Length prefix stored before every cell payload (2 bytes LE).
const CELL_LEN_SIZE: usize = 2;
/// Slot directory entry size (2 bytes LE offset from start of page).
const SLOT_SIZE: usize = 2;

/// Read-only view over a slotted B+Tree page.
pub struct SlottedPageRef<'a> {
    data: &'a [u8],
}

impl<'a> SlottedPageRef<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() < PAGE_HEADER_SIZE {
            return Err(StorageError::Corrupt("slotted page too short".into()));
        }
        let _ = PageKind::from_u8(data[0])?;
        Ok(Self { data })
    }

    /// A view over a page that [`SlottedPageRef::new`] was already given.
    #[inline]
    pub(crate) fn known(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub fn kind(&self) -> Result<PageKind> {
        PageKind::from_u8(self.data[0])
    }

    /// Whether the cells of this leaf are short ones, which have nothing that
    /// is known without it. Where they are not, this byte is 0.
    #[inline]
    pub fn short_cells(&self) -> bool {
        self.data[1] & 1 != 0
    }

    /// The kind of the page and how its cells are.
    pub(crate) fn form(&self) -> [u8; 2] {
        [self.data[0], self.data[1]]
    }

    pub fn cell_count(&self) -> usize {
        u16::from_le_bytes(self.data[2..4].try_into().unwrap()) as usize
    }

    pub fn content_start(&self) -> usize {
        u16::from_le_bytes(self.data[4..6].try_into().unwrap()) as usize
    }

    pub fn fragmented_bytes(&self) -> usize {
        u16::from_le_bytes(self.data[6..8].try_into().unwrap()) as usize
    }

    pub fn right_or_next(&self) -> PageId {
        u32::from_le_bytes(self.data[8..12].try_into().unwrap())
    }

    /// Contiguous free bytes between the slot directory and cell content area.
    pub fn contiguous_free(&self) -> usize {
        let dir_end = PAGE_HEADER_SIZE + self.cell_count() * SLOT_SIZE;
        self.content_start().saturating_sub(dir_end)
    }

    /// Total reclaimable free space (contiguous + fragmented).
    pub fn total_free(&self) -> usize {
        self.contiguous_free() + self.fragmented_bytes()
    }

    /// Whether a cell of `len` bytes can be added without moving the others.
    #[inline]
    pub(crate) fn fits(&self, len: usize) -> bool {
        self.contiguous_free() >= SLOT_SIZE + CELL_LEN_SIZE + len
    }

    /// Returns the raw payload slice of cell `index`.
    #[inline]
    pub fn cell(&self, index: usize) -> Result<&'a [u8]> {
        let found = || {
            if index >= self.cell_count() {
                return None;
            }
            let slot = self.data.get(PAGE_HEADER_SIZE + index * SLOT_SIZE..)?;
            let (len, body) = self.cell_at(slot.first_chunk()?)?;
            body.get(..len)
        };
        found().ok_or_else(|| self.no_cell(index))
    }

    /// Where each cell is, in order. `None` if the page is too short for them.
    #[inline]
    pub(crate) fn slots(&self) -> Option<&'a [[u8; SLOT_SIZE]]> {
        let slots = self.data.get(PAGE_HEADER_SIZE..)?;
        Some(slots.get(..self.cell_count() * SLOT_SIZE)?.as_chunks().0)
    }

    /// The length of the cell at `slot`, and the page from its first byte on,
    /// which may be less than the cell.
    #[inline]
    pub(crate) fn cell_at(&self, slot: &[u8; SLOT_SIZE]) -> Option<(usize, &'a [u8])> {
        let from = usize::from(u16::from_le_bytes(*slot));
        let (len, body) = self.data.get(from..)?.split_first_chunk()?;
        Some((usize::from(u16::from_le_bytes(*len)), body))
    }

    /// Why there is no cell `index`.
    #[cold]
    fn no_cell(&self, index: usize) -> StorageError {
        let count = self.cell_count();
        StorageError::Corrupt(match index < count {
            true => format!(
                "cell {index} goes past the end of its page of {} bytes",
                self.data.len()
            ),
            false => format!("cell index {index} out of bounds (count={count})"),
        })
    }
}

/// Mutable view over a slotted B+Tree page.
pub struct SlottedPageMut<'a> {
    data: &'a mut [u8],
}

impl<'a> SlottedPageMut<'a> {
    /// Initializes a blank slotted page of `kind`.
    pub fn init(data: &'a mut [u8], kind: PageKind) -> Self {
        let len = data.len();
        data.fill(0);
        data[0] = kind as u8;
        data[4..6].copy_from_slice(&(len as u16).to_le_bytes());
        Self { data }
    }

    /// How long a page has to be to have `cells`.
    pub(crate) fn len_with(cells: &[&[u8]]) -> usize {
        let each = cells
            .iter()
            .map(|cell| SLOT_SIZE + CELL_LEN_SIZE + cell.len());
        PAGE_HEADER_SIZE + each.sum::<usize>()
    }

    /// Writes a page anew, of the form of another, with `cells` and the page
    /// that comes after it.
    /// `Err(PageFull)`, and nothing written, if they do not fit.
    pub(crate) fn write(
        data: &'a mut [u8],
        form: [u8; 2],
        next: PageId,
        cells: &[&[u8]],
    ) -> Result<Self> {
        if Self::len_with(cells) > data.len() {
            return Err(StorageError::PageFull);
        }
        let mut page = Self::init(data, PageKind::from_u8(form[0])?);
        page.data[1] = form[1];
        page.set_right_or_next(next);
        let mut start = page.data.len();
        for (i, cell) in cells.iter().enumerate() {
            let end = start;
            start -= CELL_LEN_SIZE + cell.len();
            let (len, body) = page.data[start..end].split_at_mut(CELL_LEN_SIZE);
            len.copy_from_slice(&(cell.len() as u16).to_le_bytes());
            body.copy_from_slice(cell);
            let slot = PAGE_HEADER_SIZE + i * SLOT_SIZE;
            page.data[slot..slot + SLOT_SIZE].copy_from_slice(&(start as u16).to_le_bytes());
        }
        page.set_content_start(start);
        page.set_cell_count(cells.len());
        Ok(page)
    }

    pub fn from_existing(data: &'a mut [u8]) -> Result<Self> {
        if data.len() < PAGE_HEADER_SIZE {
            return Err(StorageError::Corrupt("slotted page too short".into()));
        }
        let _ = PageKind::from_u8(data[0])?;
        Ok(Self { data })
    }

    /// A view over a page that was already seen to be one of cells.
    #[inline]
    pub(crate) fn known(data: &'a mut [u8]) -> Self {
        Self { data }
    }

    pub fn as_ref(&self) -> SlottedPageRef<'_> {
        SlottedPageRef { data: self.data }
    }

    pub fn kind(&self) -> Result<PageKind> {
        self.as_ref().kind()
    }

    pub fn cell_count(&self) -> usize {
        self.as_ref().cell_count()
    }

    pub fn right_or_next(&self) -> PageId {
        self.as_ref().right_or_next()
    }

    pub fn set_right_or_next(&mut self, page_id: PageId) {
        self.data[8..12].copy_from_slice(&page_id.to_le_bytes());
    }

    /// Says how the cells of a leaf are, before it has any.
    pub(crate) fn set_short_cells(&mut self, short: bool) {
        self.data[1] = u8::from(short);
    }

    fn set_cell_count(&mut self, count: usize) {
        self.data[2..4].copy_from_slice(&(count as u16).to_le_bytes());
    }

    fn set_content_start(&mut self, start: usize) {
        self.data[4..6].copy_from_slice(&(start as u16).to_le_bytes());
    }

    fn set_fragmented_bytes(&mut self, bytes: usize) {
        self.data[6..8].copy_from_slice(&(bytes as u16).to_le_bytes());
    }

    /// Maximum single cell payload size that can ever fit in an empty page.
    pub fn max_cell_payload(page_size: usize) -> usize {
        page_size - PAGE_HEADER_SIZE - SLOT_SIZE - CELL_LEN_SIZE
    }

    /// Inserts `payload` at logical slot `index` (`0..=cell_count`), compacting
    /// fragmented free space automatically if needed. Returns `Err(PageFull)`
    /// without mutating the page if it cannot fit.
    pub fn insert_cell(&mut self, index: usize, payload: &[u8]) -> Result<()> {
        let count = self.cell_count();
        assert!(index <= count, "insert index out of bounds");
        let needed_body = CELL_LEN_SIZE + payload.len();
        let needed_total = SLOT_SIZE + needed_body;

        if self.as_ref().total_free() < needed_total {
            return Err(StorageError::PageFull);
        }
        if self.as_ref().contiguous_free() < needed_total {
            self.compact()?;
        }
        debug_assert!(self.as_ref().contiguous_free() >= needed_total);

        self.insert_fitting(index, [payload]);
        Ok(())
    }

    /// Inserts a cell made of `parts` at logical slot `index`, in a page that
    /// [`SlottedPageRef::fits`] it.
    #[inline]
    pub(crate) fn insert_fitting<const N: usize>(&mut self, index: usize, parts: [&[u8]; N]) {
        let count = self.cell_count();
        let len: usize = parts.iter().map(|part| part.len()).sum();
        let new_start = self.as_ref().content_start() - CELL_LEN_SIZE - len;
        self.data[new_start..new_start + 2].copy_from_slice(&(len as u16).to_le_bytes());
        let mut at = new_start + CELL_LEN_SIZE;
        for part in parts {
            self.data[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        self.set_content_start(new_start);

        // Shift slot directory entries `[index..count]` right by one slot.
        let src_start = PAGE_HEADER_SIZE + index * SLOT_SIZE;
        let src_end = PAGE_HEADER_SIZE + count * SLOT_SIZE;
        if index < count {
            self.data
                .copy_within(src_start..src_end, src_start + SLOT_SIZE);
        }
        self.data[src_start..src_start + 2].copy_from_slice(&(new_start as u16).to_le_bytes());
        self.set_cell_count(count + 1);
    }

    /// Deletes cell at logical slot `index` and marks its body as fragmented free space.
    pub fn delete_cell(&mut self, index: usize) -> Result<()> {
        let count = self.cell_count();
        if index >= count {
            return Err(StorageError::Corrupt(format!(
                "delete index {index} out of bounds (count={count})"
            )));
        }
        let body_len = CELL_LEN_SIZE + self.as_ref().cell(index)?.len();
        let frag = self.as_ref().fragmented_bytes() + body_len;
        self.set_fragmented_bytes(frag);

        // Shift slot directory left.
        let dst_start = PAGE_HEADER_SIZE + index * SLOT_SIZE;
        let src_start = dst_start + SLOT_SIZE;
        let src_end = PAGE_HEADER_SIZE + count * SLOT_SIZE;
        if src_start < src_end {
            self.data.copy_within(src_start..src_end, dst_start);
        }
        // Zero trailing vacated slot for determinism.
        self.data[src_end - SLOT_SIZE..src_end].fill(0);
        self.set_cell_count(count - 1);
        Ok(())
    }

    /// Deletes the cells at `indexes`, which are in order and each once, as
    /// [`SlottedPageMut::delete_cell`] does with one.
    pub(crate) fn delete_cells(&mut self, indexes: &[usize]) -> Result<()> {
        debug_assert!(indexes.windows(2).all(|two| two[0] < two[1]));
        let Some(&first) = indexes.first() else {
            return Ok(());
        };
        let count = self.cell_count();
        let page = self.as_ref();
        let mut frag = page.fragmented_bytes();
        for &index in indexes {
            frag += CELL_LEN_SIZE + page.cell(index)?.len();
        }
        self.set_fragmented_bytes(frag);

        // Shift the slots between them left.
        let slot = |index: usize| PAGE_HEADER_SIZE + index * SLOT_SIZE;
        let mut to = slot(first);
        let ends = indexes[1..].iter().copied().chain([count]);
        for (index, end) in indexes.iter().zip(ends) {
            let kept = slot(index + 1)..slot(end);
            let len = kept.len();
            self.data.copy_within(kept, to);
            to += len;
        }
        // Zero trailing vacated slots for determinism.
        self.data[to..slot(count)].fill(0);
        self.set_cell_count(count - indexes.len());
        Ok(())
    }

    /// Replaces cell at `index` with `payload`. If it doesn't fit, leaves the
    /// page unchanged and returns `Err(PageFull)`.
    pub fn replace_cell(&mut self, index: usize, payload: &[u8]) -> Result<()> {
        let old_len = self.as_ref().cell(index)?.len();
        if payload.len() <= old_len {
            // Fast in-place overwrite when new payload fits in old slot.
            let slot = PAGE_HEADER_SIZE + index * SLOT_SIZE;
            let off = usize::from(u16::from_le_bytes([self.data[slot], self.data[slot + 1]]));
            self.data[off..off + 2].copy_from_slice(&(payload.len() as u16).to_le_bytes());
            self.data[off + 2..off + 2 + payload.len()].copy_from_slice(payload);
            let saved = old_len - payload.len();
            if saved > 0 {
                let frag = self.as_ref().fragmented_bytes() + saved;
                self.set_fragmented_bytes(frag);
            }
            return Ok(());
        }
        let extra = payload.len() - old_len;
        if self.as_ref().total_free() < extra {
            return Err(StorageError::PageFull);
        }
        // Delete + insert is safe because total_free >= extra guarantees space.
        self.delete_cell(index)?;
        self.insert_cell(index, payload)
    }

    /// Defragments all live cells tightly at the end of the page.
    pub fn compact(&mut self) -> Result<()> {
        let before = self.data.to_vec();
        let page = SlottedPageRef::new(&before)?;
        let cells: Result<Vec<&[u8]>> = (0..page.cell_count()).map(|i| page.cell(i)).collect();
        let next = page.right_or_next();
        SlottedPageMut::write(&mut *self.data, page.form(), next, &cells?).map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// OverflowPage
// ---------------------------------------------------------------------------

/// Usable payload offset in an overflow page (`16` header + `4` payload length).
pub const OVERFLOW_DATA_OFFSET: usize = PAGE_HEADER_SIZE + 4;

pub struct OverflowPage;

impl OverflowPage {
    pub fn max_payload(page_size: usize) -> usize {
        page_size - OVERFLOW_DATA_OFFSET
    }

    pub fn write(buf: &mut [u8], next_page: PageId, chunk: &[u8]) {
        assert!(chunk.len() <= Self::max_payload(buf.len()));
        buf.fill(0);
        buf[0] = PageKind::Overflow as u8;
        buf[8..12].copy_from_slice(&next_page.to_le_bytes());
        buf[16..20].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
        buf[OVERFLOW_DATA_OFFSET..OVERFLOW_DATA_OFFSET + chunk.len()].copy_from_slice(chunk);
    }

    pub fn read(buf: &[u8]) -> Result<(PageId, &[u8])> {
        if buf.len() < OVERFLOW_DATA_OFFSET || PageKind::from_u8(buf[0])? != PageKind::Overflow {
            return Err(StorageError::Corrupt("expected overflow page".into()));
        }
        let next = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let len = u32::from_le_bytes(buf[16..20].try_into().unwrap()) as usize;
        let end = OVERFLOW_DATA_OFFSET + len;
        if end > buf.len() {
            return Err(StorageError::Corrupt(format!(
                "overflow payload length {len} exceeds page size"
            )));
        }
        Ok((next, &buf[OVERFLOW_DATA_OFFSET..end]))
    }
}

// ---------------------------------------------------------------------------
// FreelistTrunk
// ---------------------------------------------------------------------------

/// Offset where recycled `PageId` entries start on a `FreelistTrunk` page.
const FREELIST_ENTRIES_OFFSET: usize = PAGE_HEADER_SIZE + 4;

pub struct FreelistTrunk;

impl FreelistTrunk {
    pub fn capacity(page_size: usize) -> usize {
        (page_size - FREELIST_ENTRIES_OFFSET) / 4
    }

    pub fn init(buf: &mut [u8], next_trunk: PageId) {
        buf.fill(0);
        buf[0] = PageKind::FreelistTrunk as u8;
        buf[8..12].copy_from_slice(&next_trunk.to_le_bytes());
        buf[16..20].copy_from_slice(&0u32.to_le_bytes());
    }

    pub fn next_trunk(buf: &[u8]) -> Result<PageId> {
        if buf.len() < FREELIST_ENTRIES_OFFSET
            || PageKind::from_u8(buf[0])? != PageKind::FreelistTrunk
        {
            return Err(StorageError::Corrupt("expected freelist trunk page".into()));
        }
        Ok(u32::from_le_bytes(buf[8..12].try_into().unwrap()))
    }

    pub fn count(buf: &[u8]) -> Result<usize> {
        if buf.len() < FREELIST_ENTRIES_OFFSET
            || PageKind::from_u8(buf[0])? != PageKind::FreelistTrunk
        {
            return Err(StorageError::Corrupt("expected freelist trunk page".into()));
        }
        let c = u32::from_le_bytes(buf[16..20].try_into().unwrap()) as usize;
        if c > Self::capacity(buf.len()) {
            return Err(StorageError::Corrupt(format!(
                "freelist trunk count {c} exceeds capacity"
            )));
        }
        Ok(c)
    }

    pub fn push(buf: &mut [u8], page_id: PageId) -> Result<bool> {
        let c = Self::count(buf)?;
        if c >= Self::capacity(buf.len()) {
            return Ok(false);
        }
        let pos = FREELIST_ENTRIES_OFFSET + c * 4;
        buf[pos..pos + 4].copy_from_slice(&page_id.to_le_bytes());
        buf[16..20].copy_from_slice(&((c + 1) as u32).to_le_bytes());
        Ok(true)
    }

    pub fn pop(buf: &mut [u8]) -> Result<Option<PageId>> {
        let c = Self::count(buf)?;
        if c == 0 {
            return Ok(None);
        }
        let pos = FREELIST_ENTRIES_OFFSET + (c - 1) * 4;
        let id = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
        buf[pos..pos + 4].fill(0);
        buf[16..20].copy_from_slice(&((c - 1) as u32).to_le_bytes());
        Ok(Some(id))
    }

    pub fn entries(buf: &[u8]) -> Result<Vec<PageId>> {
        let c = Self::count(buf)?;
        let mut out = Vec::with_capacity(c);
        for i in 0..c {
            let pos = FREELIST_ENTRIES_OFFSET + i * 4;
            out.push(u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_and_corruption_detection() {
        let header = DbHeader::new(DEFAULT_PAGE_SIZE as u16);
        let mut bytes = header.encode();
        assert_eq!(bytes.len(), DEFAULT_PAGE_SIZE);
        assert_eq!(DbHeader::decode(&bytes).unwrap(), header);

        // Corrupt a byte inside the header.
        bytes[16] ^= 0x01;
        assert!(matches!(
            DbHeader::decode(&bytes),
            Err(StorageError::Corrupt(_))
        ));

        // Legacy v1 version rejected clearly.
        let mut v1 = vec![0u8; DEFAULT_PAGE_SIZE];
        v1[0..8].copy_from_slice(&MAGIC);
        v1[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(
            DbHeader::decode(&v1),
            Err(StorageError::UnsupportedVersion {
                found: 1,
                supported: 2
            })
        ));
    }

    #[test]
    fn page_checksum_detects_bitrot_and_misdirected_write() {
        let mut page = vec![0u8; DEFAULT_PAGE_SIZE];
        let mut sp = SlottedPageMut::init(&mut page, PageKind::TableLeaf);
        sp.insert_cell(0, b"payload").unwrap();
        stamp_page_checksum(7, &mut page);

        verify_page_checksum(7, &page).unwrap();
        // Same bytes at wrong PageId -> misdirected write detected!
        assert!(verify_page_checksum(8, &page).is_err());

        // Single bit flip detected!
        page[DEFAULT_PAGE_SIZE - 1] ^= 0x80;
        assert!(verify_page_checksum(7, &page).is_err());
    }

    #[test]
    fn slotted_page_insert_delete_replace_compact() {
        let mut buf = vec![0u8; 512];
        let mut page = SlottedPageMut::init(&mut buf, PageKind::TableLeaf);
        for i in 0..10u8 {
            let payload = vec![i; 30];
            page.insert_cell(i as usize, &payload).unwrap();
        }
        assert_eq!(page.cell_count(), 10);

        // Delete half the cells to create fragmentation.
        for i in (0..10).rev().step_by(2) {
            page.delete_cell(i).unwrap();
        }
        assert_eq!(page.cell_count(), 5);

        // Inserting more cells triggers automatic compaction.
        for i in 0..8u8 {
            page.insert_cell(0, &[100 + i; 30]).unwrap();
        }
        assert_eq!(page.cell_count(), 13);
        assert_eq!(page.as_ref().cell(0).unwrap(), &vec![107; 30]);

        // Replace in-place (smaller) and larger.
        page.replace_cell(0, b"small").unwrap();
        assert_eq!(page.as_ref().cell(0).unwrap(), b"small");
        page.replace_cell(0, &[42; 40]).unwrap();
        assert_eq!(page.as_ref().cell(0).unwrap(), &vec![42; 40]);
    }

    #[test]
    fn freelist_trunk_push_pop() {
        let mut buf = vec![0u8; DEFAULT_PAGE_SIZE];
        FreelistTrunk::init(&mut buf, 99);
        assert_eq!(FreelistTrunk::next_trunk(&buf).unwrap(), 99);
        assert!(FreelistTrunk::push(&mut buf, 10).unwrap());
        assert!(FreelistTrunk::push(&mut buf, 20).unwrap());
        assert_eq!(FreelistTrunk::count(&buf).unwrap(), 2);
        assert_eq!(FreelistTrunk::pop(&mut buf).unwrap(), Some(20));
        assert_eq!(FreelistTrunk::pop(&mut buf).unwrap(), Some(10));
        assert_eq!(FreelistTrunk::pop(&mut buf).unwrap(), None);
    }
}
