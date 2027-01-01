//! Compact binary record encoding and order-preserving index key encoding.
//!
//! - **Row records**: compact tagged values (LEB128 varints, zigzag signed
//!   integers, IEEE-754 LE reals, length-prefixed UTF-8/blobs).
//! - **Index keys**: byte-comparable encoding where `[u8]::cmp` matches
//!   FerrousDB's total SQL ordering (`NULL` smallest in ASC, largest in DESC;
//!   `Text < Integer < Boolean < Real < Blob`), suffixed with the 8-byte
//!   order-preserving `RowId` so every entry in an `IndexBTree` is unique.

use crate::error::{Result, StorageError};

/// Row identifier (monotonic 64-bit signed integer).
pub type RowId = i64;

/// Storage-layer column value (decoupled from SQL-layer types).
#[derive(Debug, Clone, PartialEq)]
pub enum StorageValue {
    Null,
    Text(String),
    Integer(i64),
    Boolean(bool),
    Real(f64),
    Blob(Box<[u8]>),
}

// ---------------------------------------------------------------------------
// LEB128 & ZigZag helpers
// ---------------------------------------------------------------------------

#[inline]
pub fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

#[inline]
pub fn get_uvarint(input: &[u8], cursor: &mut usize) -> Result<u64> {
    // Most are of one byte or of two.
    if let Some(&first) = input.get(*cursor) {
        if first < 0x80 {
            *cursor += 1;
            return Ok(u64::from(first));
        }
        if let Some(&second) = input.get(*cursor + 1) {
            if second < 0x80 {
                *cursor += 2;
                return Ok(u64::from(first & 0x7F) | u64::from(second) << 7);
            }
        }
    }
    get_long_uvarint(input, cursor)
}

fn get_long_uvarint(input: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        if *cursor >= input.len() {
            return Err(StorageError::Corrupt("truncated varint".into()));
        }
        let byte = input[*cursor];
        *cursor += 1;
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(StorageError::Corrupt("varint overflow".into()));
        }
        result |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

#[inline]
pub fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
pub fn zigzag_decode(v: u64) -> i64 {
    ((v >> 1) as i64) ^ (-((v & 1) as i64))
}

// ---------------------------------------------------------------------------
// Row Record Codec
// ---------------------------------------------------------------------------

pub const REC_NULL: u8 = 0;
pub const REC_INT: u8 = 1;
pub const REC_TEXT: u8 = 2;
pub const REC_FALSE: u8 = 3;
pub const REC_TRUE: u8 = 4;
pub const REC_REAL: u8 = 5;
pub const REC_BLOB: u8 = 6;

/// Skips one encoded column payload given its `tag`, advancing `*cursor`.
#[inline]
pub fn skip_record_value(tag: u8, bytes: &[u8], cursor: &mut usize) -> Result<()> {
    match tag {
        REC_NULL | REC_FALSE | REC_TRUE => Ok(()),
        REC_INT => {
            // No more bytes than a number of 64 bits takes, the last of which
            // is the first without its high bit.
            let mut at = *cursor;
            loop {
                match bytes.get(at) {
                    Some(byte) if byte & 0x80 == 0 => {
                        *cursor = at + 1;
                        return Ok(());
                    }
                    Some(_) if at - *cursor < 9 => at += 1,
                    // It says what is wrong with it.
                    _ => return get_uvarint(bytes, cursor).map(|_| ()),
                }
            }
        }
        REC_REAL => {
            let end = *cursor + 8;
            if end > bytes.len() {
                return Err(StorageError::Corrupt("truncated real value".into()));
            }
            *cursor = end;
            Ok(())
        }
        REC_TEXT | REC_BLOB => {
            let len = get_uvarint(bytes, cursor)? as usize;
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| StorageError::Corrupt("length overflow".into()))?;
            if end > bytes.len() {
                return Err(StorageError::Corrupt("truncated variable value".into()));
            }
            *cursor = end;
            Ok(())
        }
        other => Err(StorageError::Corrupt(format!(
            "unknown record value tag {other}"
        ))),
    }
}

/// Encodes a slice of column values into compact binary record bytes.
pub fn encode_record(values: &[StorageValue]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 8 + 4);
    encode_record_into(values, &mut out);
    out
}

/// Appends encoded column values into `out` (clearing `out` first).
pub fn encode_record_into(values: &[StorageValue], out: &mut Vec<u8>) {
    out.clear();
    put_uvarint(out, values.len() as u64);
    for value in values {
        put_record_value(out, value.into());
    }
}

/// Appends one column of a record, which starts with how many there are.
#[inline]
pub fn put_record_value(out: &mut Vec<u8>, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => out.push(REC_NULL),
        ValueRef::Integer(n) => {
            out.push(REC_INT);
            put_uvarint(out, zigzag_encode(n));
        }
        ValueRef::Text(s) => {
            out.push(REC_TEXT);
            put_uvarint(out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        ValueRef::Boolean(false) => out.push(REC_FALSE),
        ValueRef::Boolean(true) => out.push(REC_TRUE),
        ValueRef::Real(r) => {
            out.push(REC_REAL);
            // Normalize -0.0 to +0.0 for deterministic representation.
            let normalized = if r == 0.0 { 0.0f64 } else { r };
            out.extend_from_slice(&normalized.to_le_bytes());
        }
        ValueRef::Blob(bytes) => {
            out.push(REC_BLOB);
            put_uvarint(out, bytes.len() as u64);
            out.extend_from_slice(bytes);
        }
    }
}

/// Decodes binary record bytes back into column values.
pub fn decode_record(bytes: &[u8]) -> Result<Vec<StorageValue>> {
    let mut cur = 0usize;
    let count = get_uvarint(bytes, &mut cur)? as usize;
    if count > bytes.len() {
        return Err(StorageError::Corrupt(format!(
            "record column count {count} exceeds byte length {}",
            bytes.len()
        )));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if cur >= bytes.len() {
            return Err(StorageError::Corrupt("truncated record column".into()));
        }
        let tag = bytes[cur];
        cur += 1;
        let val = match tag {
            REC_NULL => StorageValue::Null,
            REC_INT => StorageValue::Integer(zigzag_decode(get_uvarint(bytes, &mut cur)?)),
            REC_TEXT => {
                let len = get_uvarint(bytes, &mut cur)? as usize;
                let end = cur
                    .checked_add(len)
                    .ok_or_else(|| StorageError::Corrupt("text length overflow".into()))?;
                if end > bytes.len() {
                    return Err(StorageError::Corrupt("truncated text value".into()));
                }
                let s = std::str::from_utf8(&bytes[cur..end])
                    .map_err(|_| StorageError::Corrupt("invalid UTF-8 in text value".into()))?
                    .to_string();
                cur = end;
                StorageValue::Text(s)
            }
            REC_FALSE => StorageValue::Boolean(false),
            REC_TRUE => StorageValue::Boolean(true),
            REC_REAL => {
                let end = cur + 8;
                if end > bytes.len() {
                    return Err(StorageError::Corrupt("truncated real value".into()));
                }
                let r = f64::from_le_bytes(bytes[cur..end].try_into().unwrap());
                if !r.is_finite() {
                    return Err(StorageError::Corrupt("non-finite real value".into()));
                }
                cur = end;
                StorageValue::Real(r)
            }
            REC_BLOB => {
                let len = get_uvarint(bytes, &mut cur)? as usize;
                let end = cur
                    .checked_add(len)
                    .ok_or_else(|| StorageError::Corrupt("blob length overflow".into()))?;
                if end > bytes.len() {
                    return Err(StorageError::Corrupt("truncated blob value".into()));
                }
                let b: Box<[u8]> = bytes[cur..end].into();
                cur = end;
                StorageValue::Blob(b)
            }
            other => {
                return Err(StorageError::Corrupt(format!(
                    "unknown record value tag {other}"
                )));
            }
        };
        out.push(val);
    }
    if cur != bytes.len() {
        return Err(StorageError::Corrupt(format!(
            "trailing {} bytes in record",
            bytes.len() - cur
        )));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Order-Preserving Index Key Codec
// ---------------------------------------------------------------------------

const KEY_NULL: u8 = 0x00;
const KEY_TEXT: u8 = 0x10;
pub(crate) const KEY_INT: u8 = 0x20;
const KEY_BOOL: u8 = 0x30;
const KEY_REAL: u8 = 0x40;
const KEY_BLOB: u8 = 0x50;

/// Encodes a signed `i64` into 8 big-endian bytes preserving signed order.
#[inline]
pub fn encode_ordered_i64(v: i64) -> [u8; 8] {
    ((v as u64) ^ (1u64 << 63)).to_be_bytes()
}

/// Decodes 8 big-endian order-preserving bytes back into `i64`.
#[inline]
pub fn decode_ordered_i64(bytes: [u8; 8]) -> i64 {
    (u64::from_be_bytes(bytes) ^ (1u64 << 63)) as i64
}

/// Encodes a finite `f64` into 8 big-endian bytes preserving total numeric order.
#[inline]
pub fn encode_ordered_f64(v: f64) -> [u8; 8] {
    let v = if v == 0.0 { 0.0 } else { v };
    let bits = v.to_bits();
    let ordered = if bits >> 63 == 0 {
        bits ^ (1u64 << 63)
    } else {
        !bits
    };
    ordered.to_be_bytes()
}

/// A [`StorageValue`] that is lent, to be encoded without a copy of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ValueRef<'a> {
    Null,
    Text(&'a str),
    Integer(i64),
    Boolean(bool),
    Real(f64),
    Blob(&'a [u8]),
}

impl<'a> From<&'a StorageValue> for ValueRef<'a> {
    fn from(value: &'a StorageValue) -> Self {
        match value {
            StorageValue::Null => ValueRef::Null,
            StorageValue::Text(text) => ValueRef::Text(text),
            StorageValue::Integer(number) => ValueRef::Integer(*number),
            StorageValue::Boolean(is) => ValueRef::Boolean(*is),
            StorageValue::Real(number) => ValueRef::Real(*number),
            StorageValue::Blob(bytes) => ValueRef::Blob(bytes),
        }
    }
}

/// Encodes one key component in ascending order into `out`, then bitwise-inverts
/// those bytes when `descending` is true.
pub fn encode_key_part(out: &mut Vec<u8>, value: &StorageValue, descending: bool) {
    encode_lent_key_part(out, value.into(), descending);
}

/// As [`encode_key_part`], of a value that is only lent.
#[inline]
pub fn encode_lent_key_part(out: &mut Vec<u8>, value: ValueRef<'_>, descending: bool) {
    let start = out.len();
    encode_ascending(out, value);
    if descending {
        for b in &mut out[start..] {
            *b = !*b;
        }
    }
}

/// Encodes the entry of the row `row_id` in an ascending index of one value,
/// in a buffer that is used again: what [`encode_index_entry`] makes of it.
#[inline]
pub fn encode_entry_into(out: &mut Vec<u8>, value: ValueRef<'_>, row_id: RowId) {
    out.clear();
    encode_ascending(out, value);
    out.extend_from_slice(&encode_ordered_i64(row_id));
}

#[inline]
fn encode_ascending(out: &mut Vec<u8>, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => out.push(KEY_NULL),
        ValueRef::Text(s) => {
            out.push(KEY_TEXT);
            encode_escaped_bytes(out, s.as_bytes());
        }
        ValueRef::Integer(n) => {
            out.push(KEY_INT);
            out.extend_from_slice(&encode_ordered_i64(n));
        }
        ValueRef::Boolean(b) => {
            out.push(KEY_BOOL);
            out.push(u8::from(b));
        }
        ValueRef::Real(r) => {
            out.push(KEY_REAL);
            out.extend_from_slice(&encode_ordered_f64(r));
        }
        ValueRef::Blob(bytes) => {
            out.push(KEY_BLOB);
            encode_escaped_bytes(out, bytes);
        }
    }
}

/// Escapes `0x00` bytes as `0x00 0xFF` and terminates with `0x00 0x00`,
/// preserving exact lexicographic byte order for arbitrary byte slices.
fn encode_escaped_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

/// Encodes a full unique index entry key: `(parts..., row_id)`.
pub fn encode_index_entry(parts: &[(&StorageValue, bool)], row_id: RowId) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.len() * 12 + 8);
    for &(val, desc) in parts {
        encode_key_part(&mut out, val, desc);
    }
    out.extend_from_slice(&encode_ordered_i64(row_id));
    out
}

/// Reads back a part of an index key that is a whole number, or `None` inside
/// for NULL, and the rest of the key after it. There is nothing if it is
/// anything else.
#[inline]
pub fn decode_key_number(key: &[u8], descending: bool) -> Option<(Option<i64>, &[u8])> {
    let inverted = if descending { 0xFF } else { 0 };
    let (tag, rest) = key.split_first()?;
    match tag ^ inverted {
        KEY_NULL => Some((None, rest)),
        KEY_INT => {
            let (number, rest) = rest.split_first_chunk::<8>()?;
            let number = match descending {
                true => number.map(|byte| !byte),
                false => *number,
            };
            Some((Some(decode_ordered_i64(number)), rest))
        }
        _ => None,
    }
}

/// Extracts the trailing `RowId` from a full index entry key.
pub fn decode_index_entry_rowid(key: &[u8]) -> Result<RowId> {
    if key.len() < 8 {
        return Err(StorageError::Corrupt(
            "index key shorter than 8 bytes".into(),
        ));
    }
    let tail: [u8; 8] = key[key.len() - 8..].try_into().unwrap();
    Ok(decode_ordered_i64(tail))
}

/// Encodes the minimum possible index entry key matching prefix `parts`
/// (appending `i64::MIN` as the row_id sentinel).
pub fn encode_index_prefix_low(parts: &[(&StorageValue, bool)]) -> Vec<u8> {
    encode_index_entry(parts, i64::MIN)
}

/// Encodes the maximum possible index entry key matching prefix `parts`
/// (appending `i64::MAX` as the row_id sentinel).
pub fn encode_index_prefix_high(parts: &[(&StorageValue, bool)]) -> Vec<u8> {
    encode_index_entry(parts, i64::MAX)
}

/// Stack-allocated buffer for encoding short single-column index keys / bounds
/// without heap allocation (`Null`, `Integer`, `Boolean`, `Real`, or short `Text`/`Blob`).
pub struct StackKeyBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackKeyBuf {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Tries to encode `(value, descending, row_id)` on the stack.
    /// Returns `None` if the escaped key exceeds 64 bytes.
    #[inline]
    pub fn try_encode_single_entry(
        value: &StorageValue,
        descending: bool,
        row_id: RowId,
    ) -> Option<Self> {
        let mut out = Self {
            buf: [0u8; 64],
            len: 0,
        };
        match value {
            StorageValue::Null => {
                out.buf[0] = KEY_NULL;
                out.len = 1;
            }
            StorageValue::Integer(n) => {
                out.buf[0] = KEY_INT;
                out.buf[1..9].copy_from_slice(&encode_ordered_i64(*n));
                out.len = 9;
            }
            StorageValue::Boolean(b) => {
                out.buf[0] = KEY_BOOL;
                out.buf[1] = u8::from(*b);
                out.len = 2;
            }
            StorageValue::Real(r) => {
                out.buf[0] = KEY_REAL;
                out.buf[1..9].copy_from_slice(&encode_ordered_f64(*r));
                out.len = 9;
            }
            StorageValue::Text(s) => {
                out.push_escaped(KEY_TEXT, s.as_bytes())?;
            }
            StorageValue::Blob(b) => {
                out.push_escaped(KEY_BLOB, b)?;
            }
        }
        if descending {
            for b in &mut out.buf[..out.len] {
                *b = !*b;
            }
        }
        if out.len + 8 > out.buf.len() {
            return None;
        }
        out.buf[out.len..out.len + 8].copy_from_slice(&encode_ordered_i64(row_id));
        out.len += 8;
        Some(out)
    }

    #[inline]
    fn push_escaped(&mut self, tag: u8, bytes: &[u8]) -> Option<()> {
        // Need 1 (tag) + escaped bytes + 2 (terminator) + 8 (rowid) <= 64.
        if bytes.len() > 50 {
            return None;
        }
        self.buf[0] = tag;
        let mut pos = 1usize;
        for &b in bytes {
            if pos + 12 > self.buf.len() {
                return None;
            }
            if b == 0x00 {
                self.buf[pos] = 0x00;
                self.buf[pos + 1] = 0xFF;
                pos += 2;
            } else {
                self.buf[pos] = b;
                pos += 1;
            }
        }
        if pos + 10 > self.buf.len() {
            return None;
        }
        self.buf[pos] = 0x00;
        self.buf[pos + 1] = 0x00;
        self.len = pos + 2;
        Some(())
    }
}

/// Encodes an index key prefix without the trailing `RowId` (useful for
/// multi-column prefix range bounds).
pub fn encode_index_prefix_raw(parts: &[(&StorageValue, bool)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.len() * 12);
    for &(val, desc) in parts {
        encode_key_part(&mut out, val, desc);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_number_is_read_back_from_a_key_with_the_rest_of_it() {
        let numbers = [i64::MIN, -300, -1, 0, 1, 77, i64::MAX];
        for descending in [false, true] {
            let values = numbers.map(StorageValue::Integer).into_iter();
            for value in values.chain([StorageValue::Null]) {
                let mut key = Vec::new();
                encode_key_part(&mut key, &value, descending);
                key.extend_from_slice(b"rest");
                let (number, rest) = decode_key_number(&key, descending).unwrap();
                let expected = match value {
                    StorageValue::Integer(number) => Some(number),
                    _ => None,
                };
                assert_eq!((number, rest), (expected, b"rest".as_slice()));
                assert!(decode_key_number(&[], descending).is_none());
            }
            for value in [
                StorageValue::Text("1".to_string()),
                StorageValue::Real(1.0),
                StorageValue::Boolean(true),
            ] {
                let mut key = Vec::new();
                encode_key_part(&mut key, &value, descending);
                assert!(decode_key_number(&key, descending).is_none(), "{value:?}");
            }
            let mut key = Vec::new();
            encode_key_part(&mut key, &StorageValue::Integer(5), descending);
            assert!(decode_key_number(&key[..key.len() - 1], descending).is_none());
        }
    }

    #[test]
    fn record_roundtrip_all_types() {
        let row = vec![
            StorageValue::Null,
            StorageValue::Integer(i64::MIN),
            StorageValue::Integer(0),
            StorageValue::Integer(i64::MAX),
            StorageValue::Text("olá\0mundo".to_string()),
            StorageValue::Boolean(false),
            StorageValue::Boolean(true),
            StorageValue::Real(-123.456),
            StorageValue::Real(-0.0),
            StorageValue::Blob(vec![0, 1, 2, 255].into_boxed_slice()),
        ];
        let enc = encode_record(&row);
        let dec = decode_record(&enc).unwrap();
        assert_eq!(dec.len(), row.len());
        assert_eq!(dec[0], StorageValue::Null);
        assert_eq!(dec[1], StorageValue::Integer(i64::MIN));
        assert_eq!(dec[3], StorageValue::Integer(i64::MAX));
        assert_eq!(dec[4], StorageValue::Text("olá\0mundo".to_string()));
        assert_eq!(dec[8], StorageValue::Real(0.0));
        assert_eq!(
            dec[9],
            StorageValue::Blob(vec![0, 1, 2, 255].into_boxed_slice())
        );
    }

    #[test]
    fn ordered_index_keys_preserve_sql_order_asc_and_desc() {
        let ints = [i64::MIN, -1000, -1, 0, 1, 1000, i64::MAX];
        for w in ints.windows(2) {
            let a = encode_index_entry(&[(&StorageValue::Integer(w[0]), false)], 1);
            let b = encode_index_entry(&[(&StorageValue::Integer(w[1]), false)], 1);
            assert!(a < b, "ASC integer order failed for {:?}", w);

            let da = encode_index_entry(&[(&StorageValue::Integer(w[0]), true)], 1);
            let db = encode_index_entry(&[(&StorageValue::Integer(w[1]), true)], 1);
            assert!(da > db, "DESC integer order failed for {:?}", w);
        }

        let reals = [f64::MIN, -100.5, -0.001, 0.0, 0.001, 100.5, f64::MAX];
        for w in reals.windows(2) {
            let a = encode_index_entry(&[(&StorageValue::Real(w[0]), false)], 1);
            let b = encode_index_entry(&[(&StorageValue::Real(w[1]), false)], 1);
            assert!(a < b, "ASC real order failed for {:?}", w);
        }

        // Strings with embedded NUL bytes maintain exact lexicographic order.
        let texts = ["", "\0", "\0\0", "\0a", "a", "a\0", "a\0b", "a\x01", "ab"];
        for w in texts.windows(2) {
            let a = encode_index_entry(&[(&StorageValue::Text(w[0].into()), false)], 1);
            let b = encode_index_entry(&[(&StorageValue::Text(w[1].into()), false)], 1);
            assert!(a < b, "ASC text order failed for {:?}", w);
        }

        // NULL < non-NULL in ASC, NULL > non-NULL in DESC.
        let null_asc = encode_index_entry(&[(&StorageValue::Null, false)], 1);
        let txt_asc = encode_index_entry(&[(&StorageValue::Text(String::new()), false)], 1);
        assert!(null_asc < txt_asc);

        let null_desc = encode_index_entry(&[(&StorageValue::Null, true)], 1);
        let txt_desc = encode_index_entry(&[(&StorageValue::Text(String::new()), true)], 1);
        assert!(null_desc > txt_desc);

        // RowId extraction roundtrip.
        assert_eq!(decode_index_entry_rowid(&null_asc).unwrap(), 1);
        let neg = encode_index_entry(&[(&StorageValue::Integer(5), false)], -42);
        assert_eq!(decode_index_entry_rowid(&neg).unwrap(), -42);
    }
}
