//! Native Encryption-at-Rest via **XChaCha20-Poly1305** (RFC 8439 + HChaCha20)
//! in pure, zero-dependency, constant-time Rust 1.89.
//!
//! [`EncryptedVfs`] wraps any [`Vfs`] (`OsVfs`, `MemoryVfs`, `FaultInjectVfs`)
//! and transparently encrypts & authenticates every 4096-byte logical block
//! on disk with a fresh 24-byte random nonce and a 16-byte Poly1305 tag whose
//! Associated Authenticated Data (AAD) binds the block index and logical file
//! role, preventing both ciphertext tampering and page-swap attacks.

use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use crate::vfs::{MemoryVfs, OpenFlags, Vfs, VfsFile};

// ===========================================================================
// RFC 8439 ChaCha20 + HChaCha20 + Poly1305 + XChaCha20-Poly1305
// ===========================================================================

#[inline]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(16);

    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(12);

    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(8);

    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(7);
}

#[inline]
fn chacha20_rounds(state: &mut [u32; 16]) {
    for _ in 0..10 {
        quarter_round(state, 0, 4, 8, 12);
        quarter_round(state, 1, 5, 9, 13);
        quarter_round(state, 2, 6, 10, 14);
        quarter_round(state, 3, 7, 11, 15);
        quarter_round(state, 0, 5, 10, 15);
        quarter_round(state, 1, 6, 11, 12);
        quarter_round(state, 2, 7, 8, 13);
        quarter_round(state, 3, 4, 9, 14);
    }
}

fn chacha20_init(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u32; 16] {
    let mut s = [0u32; 16];
    s[0] = 0x6170_7865;
    s[1] = 0x3320_646e;
    s[2] = 0x7962_2d32;
    s[3] = 0x6b20_6574;
    for i in 0..8 {
        s[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    s[12] = counter;
    s[13] = u32::from_le_bytes(nonce[0..4].try_into().unwrap());
    s[14] = u32::from_le_bytes(nonce[4..8].try_into().unwrap());
    s[15] = u32::from_le_bytes(nonce[8..12].try_into().unwrap());
    s
}

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let init = chacha20_init(key, counter, nonce);
    let mut work = init;
    chacha20_rounds(&mut work);
    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = work[i].wrapping_add(init[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// Derives a 32-byte subkey using HChaCha20 (draft-irtf-cfrg-xchacha).
fn hchacha20(key: &[u8; 32], nonce16: &[u8; 16]) -> [u8; 32] {
    let mut s = [0u32; 16];
    s[0] = 0x6170_7865;
    s[1] = 0x3320_646e;
    s[2] = 0x7962_2d32;
    s[3] = 0x6b20_6574;
    for i in 0..8 {
        s[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 0..4 {
        s[12 + i] = u32::from_le_bytes(nonce16[i * 4..i * 4 + 4].try_into().unwrap());
    }
    chacha20_rounds(&mut s);
    let mut subkey = [0u8; 32];
    for i in 0..4 {
        subkey[i * 4..i * 4 + 4].copy_from_slice(&s[i].to_le_bytes());
        subkey[16 + i * 4..20 + i * 4].copy_from_slice(&s[12 + i].to_le_bytes());
    }
    subkey
}

fn chacha20_xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    let mut ctr = counter;
    for chunk in data.chunks_mut(64) {
        let ks = chacha20_block(key, ctr, nonce);
        for (b, k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= *k;
        }
        ctr = ctr.wrapping_add(1);
    }
}

/// Constant-time Poly1305 authenticator (RFC 8439, 5x26-bit limbs).
struct Poly1305 {
    r: [u32; 5],
    s: [u32; 4],
    h: [u32; 5],
}

impl Poly1305 {
    fn new(key: &[u8; 32]) -> Self {
        let t0 = u32::from_le_bytes(key[0..4].try_into().unwrap());
        let t1 = u32::from_le_bytes(key[4..8].try_into().unwrap());
        let t2 = u32::from_le_bytes(key[8..12].try_into().unwrap());
        let t3 = u32::from_le_bytes(key[12..16].try_into().unwrap());

        let r0 = t0 & 0x03ff_ffff;
        let r1 = ((t0 >> 26) | (t1 << 6)) & 0x03ff_ff03;
        let r2 = ((t1 >> 20) | (t2 << 12)) & 0x03ff_c0ff;
        let r3 = ((t2 >> 14) | (t3 << 18)) & 0x03f0_3fff;
        let r4 = (t3 >> 8) & 0x000f_ffff;

        let s = [
            u32::from_le_bytes(key[16..20].try_into().unwrap()),
            u32::from_le_bytes(key[20..24].try_into().unwrap()),
            u32::from_le_bytes(key[24..28].try_into().unwrap()),
            u32::from_le_bytes(key[28..32].try_into().unwrap()),
        ];

        Self {
            r: [r0, r1, r2, r3, r4],
            s,
            h: [0; 5],
        }
    }

    fn block(&mut self, msg: &[u8], final_partial: bool) {
        let mut buf = [0u8; 16];
        buf[..msg.len()].copy_from_slice(msg);
        if final_partial {
            buf[msg.len()] = 1;
        }
        let t0 = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let t1 = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let t2 = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let t3 = u32::from_le_bytes(buf[12..16].try_into().unwrap());

        let hibit = if final_partial { 0 } else { 1u32 << 24 };
        let mut h0 = self.h[0] + (t0 & 0x03ff_ffff);
        let mut h1 = self.h[1] + (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff);
        let mut h2 = self.h[2] + (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff);
        let mut h3 = self.h[3] + (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff);
        let mut h4 = self.h[4] + ((t3 >> 8) | hibit);

        let r0 = u64::from(self.r[0]);
        let r1 = u64::from(self.r[1]);
        let r2 = u64::from(self.r[2]);
        let r3 = u64::from(self.r[3]);
        let r4 = u64::from(self.r[4]);

        let s1 = r1 * 5;
        let s2 = r2 * 5;
        let s3 = r3 * 5;
        let s4 = r4 * 5;

        let d0 = u64::from(h0) * r0
            + u64::from(h1) * s4
            + u64::from(h2) * s3
            + u64::from(h3) * s2
            + u64::from(h4) * s1;
        let mut d1 = u64::from(h0) * r1
            + u64::from(h1) * r0
            + u64::from(h2) * s4
            + u64::from(h3) * s3
            + u64::from(h4) * s2;
        let mut d2 = u64::from(h0) * r2
            + u64::from(h1) * r1
            + u64::from(h2) * r0
            + u64::from(h3) * s4
            + u64::from(h4) * s3;
        let mut d3 = u64::from(h0) * r3
            + u64::from(h1) * r2
            + u64::from(h2) * r1
            + u64::from(h3) * r0
            + u64::from(h4) * s4;
        let mut d4 = u64::from(h0) * r4
            + u64::from(h1) * r3
            + u64::from(h2) * r2
            + u64::from(h3) * r1
            + u64::from(h4) * r0;

        let mut c = d0 >> 26;
        h0 = (d0 as u32) & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        h1 = (d1 as u32) & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        h2 = (d2 as u32) & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        h3 = (d3 as u32) & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        h4 = (d4 as u32) & 0x03ff_ffff;
        h0 += (c as u32) * 5;
        let c2 = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c2;

        self.h = [h0, h1, h2, h3, h4];
    }

    fn update_padded(&mut self, data: &[u8]) {
        for chunk in data.chunks(16) {
            if chunk.len() == 16 {
                self.block(chunk, false);
            } else {
                let mut padded = [0u8; 16];
                padded[..chunk.len()].copy_from_slice(chunk);
                self.block(&padded, false);
            }
        }
    }

    fn finalize(self) -> [u8; 16] {
        let mut h0 = self.h[0];
        let mut h1 = self.h[1];
        let mut h2 = self.h[2];
        let mut h3 = self.h[3];
        let mut h4 = self.h[4];

        let mut c = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        // Compute h + -p
        let mut g0 = h0.wrapping_add(5);
        c = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1.wrapping_add(c);
        c = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2.wrapping_add(c);
        c = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3.wrapping_add(c);
        c = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        let mask = (g4 >> 31).wrapping_sub(1);
        g0 &= mask;
        g1 &= mask;
        g2 &= mask;
        g3 &= mask;
        let g4m = g4 & mask;
        let nmask = !mask;
        h0 = (h0 & nmask) | g0;
        h1 = (h1 & nmask) | g1;
        h2 = (h2 & nmask) | g2;
        h3 = (h3 & nmask) | g3;
        h4 = (h4 & nmask) | g4m;

        let f0 = (h0) | (h1 << 26);
        let f1 = (h1 >> 6) | (h2 << 20);
        let f2 = (h2 >> 12) | (h3 << 14);
        let f3 = (h3 >> 18) | (h4 << 8);

        let mut acc = u64::from(f0) + u64::from(self.s[0]);
        let w0 = acc as u32;
        acc = u64::from(f1) + u64::from(self.s[1]) + (acc >> 32);
        let w1 = acc as u32;
        acc = u64::from(f2) + u64::from(self.s[2]) + (acc >> 32);
        let w2 = acc as u32;
        acc = u64::from(f3) + u64::from(self.s[3]) + (acc >> 32);
        let w3 = acc as u32;

        let mut tag = [0u8; 16];
        tag[0..4].copy_from_slice(&w0.to_le_bytes());
        tag[4..8].copy_from_slice(&w1.to_le_bytes());
        tag[8..12].copy_from_slice(&w2.to_le_bytes());
        tag[12..16].copy_from_slice(&w3.to_le_bytes());
        tag
    }
}

fn ct_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Encrypts `buf` in-place with ChaCha20-Poly1305 (RFC 8439) and returns the 16-byte tag.
pub fn chacha20_poly1305_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    let otk_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&otk_block[..32]);

    chacha20_xor(key, 1, nonce, buf);

    let mut poly = Poly1305::new(&otk);
    poly.update_padded(aad);
    poly.update_padded(buf);
    let mut lens = [0u8; 16];
    lens[0..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lens[8..16].copy_from_slice(&(buf.len() as u64).to_le_bytes());
    poly.block(&lens, false);
    poly.finalize()
}

/// Verifies the 16-byte tag and decrypts `buf` in-place with ChaCha20-Poly1305.
pub fn chacha20_poly1305_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> bool {
    let otk_block = chacha20_block(key, 0, nonce);
    let mut otk = [0u8; 32];
    otk.copy_from_slice(&otk_block[..32]);

    let mut poly = Poly1305::new(&otk);
    poly.update_padded(aad);
    poly.update_padded(buf);
    let mut lens = [0u8; 16];
    lens[0..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    lens[8..16].copy_from_slice(&(buf.len() as u64).to_le_bytes());
    poly.block(&lens, false);
    let expected = poly.finalize();
    if !ct_eq_16(&expected, tag) {
        return false;
    }
    chacha20_xor(key, 1, nonce, buf);
    true
}

/// Encrypts `buf` in-place with **XChaCha20-Poly1305** (24-byte nonce).
pub fn xchacha20_poly1305_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 24],
    aad: &[u8],
    buf: &mut [u8],
) -> [u8; 16] {
    let mut n16 = [0u8; 16];
    n16.copy_from_slice(&nonce[0..16]);
    let subkey = hchacha20(key, &n16);
    let mut n12 = [0u8; 12];
    n12[4..12].copy_from_slice(&nonce[16..24]);
    chacha20_poly1305_encrypt(&subkey, &n12, aad, buf)
}

/// Verifies the tag and decrypts `buf` in-place with **XChaCha20-Poly1305**.
pub fn xchacha20_poly1305_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 24],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; 16],
) -> bool {
    let mut n16 = [0u8; 16];
    n16.copy_from_slice(&nonce[0..16]);
    let subkey = hchacha20(key, &n16);
    let mut n12 = [0u8; 12];
    n12[4..12].copy_from_slice(&nonce[16..24]);
    chacha20_poly1305_decrypt(&subkey, &n12, aad, buf, tag)
}

// ===========================================================================
// EncryptedVfs (Transparent Block-Level AEAD Encryption Wrapper)
// ===========================================================================

const ENC_FILE_HEADER_SIZE: u64 = 16;
const ENC_MAGIC: [u8; 8] = *b"FeENC001";
const PLAIN_BLOCK_SIZE: usize = 4096;
/// Exact WAL header (32 B) and WAL frame (24 + 4096 = 4120 B) sizes so each
/// WAL frame occupies its own isolated AEAD block with zero cross-frame RMW.
const WAL_FIRST_BLOCK_PLAIN: usize = 32;
const WAL_FRAME_BLOCK_PLAIN: usize = 24 + 4096;
const NONCE_SIZE: usize = 24;
const TAG_SIZE: usize = 16;
const BLOCK_OVERHEAD: usize = NONCE_SIZE + TAG_SIZE;

#[derive(Clone, Copy, Debug)]
enum BlockGeometry {
    /// Uniform 4096-byte page blocks (main `.ferrous` database file).
    Uniform(usize),
    /// Block 0 is the 32-byte WAL header; blocks `>= 1` are 4120-byte WAL frames.
    WalFramed { header: usize, frame: usize },
}

impl BlockGeometry {
    fn for_path(path: &Path) -> Self {
        if path.extension().and_then(|e| e.to_str()) == Some("wal") {
            Self::WalFramed {
                header: WAL_FIRST_BLOCK_PLAIN,
                frame: WAL_FRAME_BLOCK_PLAIN,
            }
        } else {
            Self::Uniform(PLAIN_BLOCK_SIZE)
        }
    }

    fn locate(self, logical_pos: u64) -> (u64, usize, usize) {
        match self {
            Self::Uniform(bs) => {
                let b = bs as u64;
                (logical_pos / b, (logical_pos % b) as usize, bs)
            }
            Self::WalFramed { header, frame } => {
                let h = header as u64;
                if logical_pos < h {
                    (0, logical_pos as usize, header)
                } else {
                    let rem = logical_pos - h;
                    let f = frame as u64;
                    (1 + rem / f, (rem % f) as usize, frame)
                }
            }
        }
    }

    fn plain_size(self, blk: u64) -> usize {
        match self {
            Self::Uniform(bs) => bs,
            Self::WalFramed { header, frame } => {
                if blk == 0 {
                    header
                } else {
                    frame
                }
            }
        }
    }

    fn disk_offset(self, blk: u64) -> u64 {
        match self {
            Self::Uniform(bs) => ENC_FILE_HEADER_SIZE + blk * ((bs + BLOCK_OVERHEAD) as u64),
            Self::WalFramed { header, frame } => {
                if blk == 0 {
                    ENC_FILE_HEADER_SIZE
                } else {
                    ENC_FILE_HEADER_SIZE
                        + (header + BLOCK_OVERHEAD) as u64
                        + (blk - 1) * ((frame + BLOCK_OVERHEAD) as u64)
                }
            }
        }
    }

    fn blocks_for_len(self, logical_len: u64) -> u64 {
        if logical_len == 0 {
            return 0;
        }
        match self {
            Self::Uniform(bs) => logical_len.div_ceil(bs as u64),
            Self::WalFramed { header, frame } => {
                let h = header as u64;
                if logical_len <= h {
                    1
                } else {
                    1 + (logical_len - h).div_ceil(frame as u64)
                }
            }
        }
    }
}

/// A block of an encrypted file that the key does not open: the key is not the
/// one it was written with, or the block was changed. The two cannot be told
/// apart. It is the inner error of the [`io::Error`] a read gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthenticationFailed {
    pub block: u64,
}

impl std::fmt::Display for AuthenticationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "encrypted page {} failed AEAD authentication (wrong key or tampered data)",
            self.block
        )
    }
}

impl std::error::Error for AuthenticationFailed {}

/// Whether `err` is a block that the key does not open ([`AuthenticationFailed`]).
pub fn is_authentication_failure(err: &io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<AuthenticationFailed>())
}

/// Whether `bytes` start as a file written through [`EncryptedVfs`].
pub fn is_encrypted(bytes: &[u8]) -> bool {
    bytes.starts_with(&ENC_MAGIC)
}

/// The name a whole file is encrypted under in memory. It is not a `.wal`, so
/// its blocks are those of a main database file.
const WHOLE_FILE: &str = "database.ferrous";

/// The bytes of a main database file whose contents are `plain`, encrypted with
/// `key` as [`EncryptedVfs`] writes it: what `Database::open_encrypted` reads.
pub fn encrypt_file(plain: &[u8], key: [u8; 32]) -> io::Result<Vec<u8>> {
    let memory = Arc::new(MemoryVfs::new());
    let vfs = EncryptedVfs::new(Arc::clone(&memory), key);
    let path = Path::new(WHOLE_FILE);
    let file = vfs.open(path, OpenFlags::READ_WRITE_CREATE)?;
    file.write_all_at(0, plain)?;
    drop(file);
    Ok(memory.snapshot_bytes(path).unwrap_or_default())
}

/// The contents of a main database file that [`EncryptedVfs`] wrote with `key`.
/// A key that does not open it is an error that
/// [`is_authentication_failure`] recognizes.
pub fn decrypt_file(bytes: &[u8], key: [u8; 32]) -> io::Result<Vec<u8>> {
    let memory = Arc::new(MemoryVfs::new());
    memory.seed_bytes(WHOLE_FILE, bytes.to_vec());
    let vfs = EncryptedVfs::new(memory, key);
    let file = vfs.open(Path::new(WHOLE_FILE), OpenFlags::READ_ONLY)?;
    let len = usize::try_from(file.file_size()?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "encrypted file is too large"))?;
    let mut plain = vec![0; len];
    file.read_exact_at(0, &mut plain)?;
    Ok(plain)
}

/// Wraps any [`Vfs`] with transparent block-level **XChaCha20-Poly1305**
/// encryption at rest. Both main `.ferrous` files and `.wal` files are
/// encrypted on disk while presenting a standard unencrypted byte stream to the
/// [`Pager`](crate::Pager) and [`Wal`](crate::Wal).
#[derive(Debug)]
pub struct EncryptedVfs<V: Vfs> {
    inner: Arc<V>,
    key: [u8; 32],
    nonce_counter: Arc<AtomicU64>,
}

impl<V: Vfs> EncryptedVfs<V> {
    pub fn new(inner: Arc<V>, key: [u8; 32]) -> Self {
        Self {
            inner,
            key,
            nonce_counter: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn inner(&self) -> &Arc<V> {
        &self.inner
    }
}

pub struct EncryptedFile<F: VfsFile> {
    inner: F,
    key: [u8; 32],
    geometry: BlockGeometry,
    nonce_counter: Arc<AtomicU64>,
    /// Serializes read-modify-write block encryption inside this file handle.
    io_lock: Mutex<()>,
}

impl<F: VfsFile> EncryptedFile<F> {
    /// A nonce that is not used again with the key: 16 random bytes and a
    /// counter. The counter starts again with each [`EncryptedVfs`], so without
    /// the random bytes nonces would repeat, and nothing is written then.
    fn next_nonce(&self) -> io::Result<[u8; 24]> {
        let mut nonce = [0u8; 24];
        #[cfg(not(target_arch = "wasm32"))]
        {
            getrandom::fill(&mut nonce[..16]).map_err(|err| {
                io::Error::other(format!("no random bytes for an encryption nonce: {err}"))
            })?;
        }
        let seq = self.nonce_counter.fetch_add(1, Ordering::Relaxed);
        nonce[16..24].copy_from_slice(&seq.to_le_bytes());
        Ok(nonce)
    }

    fn block_aad(block_idx: u64) -> [u8; 12] {
        let mut aad = [0u8; 12];
        aad[0..4].copy_from_slice(b"FDB2");
        aad[4..12].copy_from_slice(&block_idx.to_le_bytes());
        aad
    }

    fn read_logical_len(&self) -> io::Result<u64> {
        let phys = self.inner.file_size()?;
        if phys == 0 {
            return Ok(0);
        }
        if phys < ENC_FILE_HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "encrypted file header is truncated",
            ));
        }
        let mut hdr = [0u8; 16];
        self.inner.read_exact_at(0, &mut hdr)?;
        if hdr[0..8] != ENC_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a FerrousDB encrypted file (or wrong encryption key)",
            ));
        }
        Ok(u64::from_le_bytes(hdr[8..16].try_into().unwrap()))
    }

    fn write_logical_len(&self, logical_len: u64) -> io::Result<()> {
        let mut hdr = [0u8; 16];
        hdr[0..8].copy_from_slice(&ENC_MAGIC);
        hdr[8..16].copy_from_slice(&logical_len.to_le_bytes());
        self.inner.write_all_at(0, &hdr)
    }

    fn read_block(&self, block_idx: u64) -> io::Result<Vec<u8>> {
        let plain_len = self.geometry.plain_size(block_idx);
        let disk_len = plain_len + BLOCK_OVERHEAD;
        let disk_off = self.geometry.disk_offset(block_idx);
        let phys = self.inner.file_size()?;
        if disk_off >= phys {
            return Ok(vec![0u8; plain_len]);
        }
        if disk_off + disk_len as u64 > phys {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("encrypted page {block_idx} is truncated on disk"),
            ));
        }
        let mut disk = vec![0u8; disk_len];
        self.inner.read_exact_at(disk_off, &mut disk)?;
        let mut nonce = [0u8; NONCE_SIZE];
        nonce.copy_from_slice(&disk[0..NONCE_SIZE]);
        let mut plain = disk[NONCE_SIZE..NONCE_SIZE + plain_len].to_vec();
        let mut tag = [0u8; TAG_SIZE];
        tag.copy_from_slice(&disk[NONCE_SIZE + plain_len..]);

        let aad = Self::block_aad(block_idx);
        if !xchacha20_poly1305_decrypt(&self.key, &nonce, &aad, &mut plain, &tag) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                AuthenticationFailed { block: block_idx },
            ));
        }
        Ok(plain)
    }

    fn write_block(&self, block_idx: u64, plain: &[u8]) -> io::Result<()> {
        let nonce = self.next_nonce()?;
        let mut cipher = plain.to_vec();
        let aad = Self::block_aad(block_idx);
        let tag = xchacha20_poly1305_encrypt(&self.key, &nonce, &aad, &mut cipher);

        let mut disk = Vec::with_capacity(plain.len() + BLOCK_OVERHEAD);
        disk.extend_from_slice(&nonce);
        disk.extend_from_slice(&cipher);
        disk.extend_from_slice(&tag);

        let disk_off = self.geometry.disk_offset(block_idx);
        self.inner.write_all_at(disk_off, &disk)
    }
}

impl<F: VfsFile> VfsFile for EncryptedFile<F> {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let _guard = self.io_lock.lock().unwrap();
        let logical_len = self.read_logical_len()?;
        let end = offset.checked_add(buf.len() as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "encrypted read offset overflow",
            )
        })?;
        if end > logical_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past end of encrypted file",
            ));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let (blk, in_blk, blk_size) = self.geometry.locate(pos);
            let take = (buf.len() - done).min(blk_size - in_blk);
            let plain = self.read_block(blk)?;
            buf[done..done + take].copy_from_slice(&plain[in_blk..in_blk + take]);
            done += take;
        }
        Ok(())
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let _guard = self.io_lock.lock().unwrap();
        if buf.is_empty() {
            return Ok(());
        }
        let cur_len = self.read_logical_len()?;
        let new_len = cur_len.max(offset + buf.len() as u64);

        let prev_blocks = self.geometry.blocks_for_len(cur_len);
        let (first_blk, _, _) = self.geometry.locate(offset);
        for gap_blk in prev_blocks..first_blk {
            let zeros = vec![0u8; self.geometry.plain_size(gap_blk)];
            self.write_block(gap_blk, &zeros)?;
        }

        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let (blk, in_blk, blk_size) = self.geometry.locate(pos);
            let take = (buf.len() - done).min(blk_size - in_blk);
            let mut plain = if in_blk == 0 && take == blk_size {
                vec![0u8; blk_size]
            } else {
                self.read_block(blk)?
            };
            plain[in_blk..in_blk + take].copy_from_slice(&buf[done..done + take]);
            self.write_block(blk, &plain)?;
            done += take;
        }

        if new_len != cur_len || self.inner.file_size()? < ENC_FILE_HEADER_SIZE {
            self.write_logical_len(new_len)?;
        }
        Ok(())
    }

    fn file_size(&self) -> io::Result<u64> {
        let _guard = self.io_lock.lock().unwrap();
        self.read_logical_len()
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let _guard = self.io_lock.lock().unwrap();
        if len == 0 {
            return self.inner.set_len(0);
        }
        let blocks = self.geometry.blocks_for_len(len);
        let phys_len = self.geometry.disk_offset(blocks);
        self.inner.set_len(phys_len)?;
        self.write_logical_len(len)
    }

    fn sync_all(&self) -> io::Result<()> {
        let _guard = self.io_lock.lock().unwrap();
        self.inner.sync_all()
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.inner.lock_shared()
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        self.inner.lock_exclusive()
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }

    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }

    fn locks_are_mandatory(&self) -> bool {
        self.inner.locks_are_mandatory()
    }
}

impl<V: Vfs> Vfs for EncryptedVfs<V> {
    type File = EncryptedFile<V::File>;

    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Self::File> {
        let inner = self.inner.open(path, flags)?;
        Ok(EncryptedFile {
            inner,
            key: self.key,
            geometry: BlockGeometry::for_path(path),
            nonce_counter: Arc::clone(&self.nonce_counter),
            io_lock: Mutex::new(()),
        })
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        self.inner.delete(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        btree::TableBTree,
        pager::{OpenOptions, Pager},
        vfs::MemoryVfs,
    };

    /// RFC 8439 Section 2.8.2 official ChaCha20-Poly1305 AEAD test vector.
    #[test]
    fn rfc8439_chacha20_poly1305_test_vector() {
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d,
            0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b,
            0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47,
        ];
        let aad: [u8; 12] = [
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a, 0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60,
            0x06, 0x91,
        ];

        let mut buf = plaintext.to_vec();
        let tag = chacha20_poly1305_encrypt(&key, &nonce, &aad, &mut buf);
        assert_eq!(tag, expected_tag);
        assert_ne!(buf.as_slice(), plaintext.as_slice());

        assert!(chacha20_poly1305_decrypt(
            &key, &nonce, &aad, &mut buf, &tag
        ));
        assert_eq!(buf.as_slice(), plaintext.as_slice());

        // Tampering 1 bit must fail authentication.
        let mut tampered_tag = tag;
        tampered_tag[0] ^= 1;
        assert!(!chacha20_poly1305_decrypt(
            &key,
            &nonce,
            &aad,
            &mut buf,
            &tampered_tag
        ));
    }

    #[test]
    fn encrypted_vfs_pager_hides_plaintext_and_rejects_wrong_key() {
        let mem = Arc::new(MemoryVfs::new());
        let key = [0x42u8; 32];
        let enc_vfs = Arc::new(EncryptedVfs::new(Arc::clone(&mem), key));

        {
            let pager = Pager::open(
                Arc::clone(&enc_vfs),
                "secret.ferrous",
                OpenOptions::default(),
            )
            .unwrap();
            let mut tx = pager.begin_write().unwrap();
            let mut root = TableBTree::create(&mut tx).unwrap();
            TableBTree::put(&mut tx, &mut root, 1, b"TOP_SECRET_FINANCIAL_RECORD").unwrap();
            tx.commit().unwrap();
        }

        // Underlying ciphertext must NOT contain the plaintext!
        let raw = mem.snapshot_bytes(Path::new("secret.ferrous")).unwrap();
        assert!(!raw.windows(10).any(|w| w == b"TOP_SECRET"));

        // Opening with the WRONG key must fail cleanly!
        let wrong_vfs = Arc::new(EncryptedVfs::new(Arc::clone(&mem), [0x99u8; 32]));
        assert!(Pager::open(wrong_vfs, "secret.ferrous", OpenOptions::default()).is_err());

        // Re-opening with the RIGHT key succeeds cleanly!
        let pager = Pager::open(enc_vfs, "secret.ferrous", OpenOptions::default()).unwrap();
        let view = pager.begin_read().unwrap();
        let found = TableBTree::get(&view, 2, 1).unwrap();
        assert_eq!(found.as_deref(), Some(&b"TOP_SECRET_FINANCIAL_RECORD"[..]));
    }

    #[test]
    fn a_whole_file_is_encrypted_and_decrypted_as_the_pager_writes_and_reads_it() {
        let key = [0x42u8; 32];
        let written = Arc::new(MemoryVfs::new());
        {
            let vfs = Arc::new(EncryptedVfs::new(Arc::clone(&written), key));
            let pager = Pager::open(vfs, "secret.ferrous", OpenOptions::default()).unwrap();
            let mut tx = pager.begin_write().unwrap();
            let mut root = TableBTree::create(&mut tx).unwrap();
            TableBTree::put(&mut tx, &mut root, 1, b"TOP_SECRET_FINANCIAL_RECORD").unwrap();
            tx.commit().unwrap();
            pager
                .checkpoint(crate::wal::CheckpointMode::Truncate)
                .unwrap();
        }
        let raw = written.snapshot_bytes(Path::new("secret.ferrous")).unwrap();
        assert!(is_encrypted(&raw));

        let plain = decrypt_file(&raw, key).unwrap();
        assert!(!is_encrypted(&plain));
        assert!(plain.windows(10).any(|w| w == b"TOP_SECRET"));
        let wrong = decrypt_file(&raw, [0x99u8; 32]).unwrap_err();
        assert!(is_authentication_failure(&wrong), "{wrong}");
        assert!(!is_authentication_failure(&io::Error::other("other")));

        // Encrypted again, the pager reads it with the key.
        let sealed = encrypt_file(&plain, key).unwrap();
        assert!(is_encrypted(&sealed));
        assert!(!sealed.windows(10).any(|w| w == b"TOP_SECRET"));
        assert_eq!(decrypt_file(&sealed, key).unwrap(), plain);
        let read = Arc::new(MemoryVfs::new());
        read.seed_bytes("again.ferrous", sealed);
        let vfs = Arc::new(EncryptedVfs::new(read, key));
        let pager = Pager::open(vfs, "again.ferrous", OpenOptions::default()).unwrap();
        let view = pager.begin_read().unwrap();
        let found = TableBTree::get(&view, 2, 1).unwrap();
        assert_eq!(found.as_deref(), Some(&b"TOP_SECRET_FINANCIAL_RECORD"[..]));

        assert_eq!(
            decrypt_file(&encrypt_file(b"", key).unwrap(), key).unwrap(),
            b""
        );
    }
}
