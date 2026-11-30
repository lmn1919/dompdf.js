//! Pure-Rust DEFLATE compressor (fixed Huffman + LZ77).
//!
//! Implements RFC 1951 deflate compression using fixed Huffman codes.
//! No third-party dependencies - std only.
//!
//! Strategy: single block, BFINAL=1, BTYPE=01 (fixed Huffman).
//! LZ77 with hash-chain matching (32K window), greedy match selection.
//! Falls back to stored blocks when compression fails to shrink data.

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const WINDOW_SIZE: usize = 32768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const HASH_BITS: u32 = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const HASH_MASK: usize = HASH_SIZE - 1;
const MAX_CHAIN: usize = 128;

// Length codes 257-285: base lengths and extra bits (RFC 1951 §3.2.5).
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

// Distance codes 0-29: base distances and extra bits.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

// Fixed Huffman code lengths for literal/length symbols (RFC 1951 §3.2.6):
// 0-143: 8 bits, 144-255: 9 bits, 256-279: 7 bits, 280-287: 8 bits.
const FIXED_LITERAL_BITS: [u8; 288] = {
    let mut a = [0u8; 288];
    let mut i = 0;
    while i < 144 {
        a[i] = 8;
        i += 1;
    }
    while i < 256 {
        a[i] = 9;
        i += 1;
    }
    while i < 280 {
        a[i] = 7;
        i += 1;
    }
    while i < 288 {
        a[i] = 8;
        i += 1;
    }
    a
};

const fn reverse_bits_const(mut v: u32, n: u8) -> u32 {
    let mut r = 0u32;
    let mut i = 0;
    while i < n {
        r = (r << 1) | (v & 1);
        v >>= 1;
        i += 1;
    }
    r
}

/// Precomputed, bit-reversed fixed Huffman codes for literal/length symbols.
/// Each entry packs (reversed_code << 8) | bit_length.
const FIXED_CODES_REV: [u32; 288] = {
    let mut bl_count = [0u32; 16];
    let mut i = 0;
    while i < 288 {
        bl_count[FIXED_LITERAL_BITS[i] as usize] += 1;
        i += 1;
    }
    let mut next_code = [0u32; 16];
    let mut code: u32 = 0;
    let mut bits = 1usize;
    while bits <= 15 {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
        bits += 1;
    }
    let mut codes = [0u32; 288];
    let mut n = 0;
    while n < 288 {
        let len = FIXED_LITERAL_BITS[n];
        if len != 0 {
            let c = next_code[len as usize];
            next_code[len as usize] = c + 1;
            codes[n] = (reverse_bits_const(c, len) << 8) | (len as u32);
        }
        n += 1;
    }
    codes
};

/// Precomputed bit-reversed 5-bit fixed distance codes (0..29).
const DIST_CODES_REV: [u32; 30] = {
    let mut a = [0u32; 30];
    let mut i = 0u32;
    while i < 30 {
        a[i as usize] = reverse_bits_const(i, 5);
        i += 1;
    }
    a
};

/// Precomputed length -> index in LENGTH_BASE (0..28) for lengths 3..=258.
const LEN_INDEX: [u8; 259] = {
    let mut a = [0u8; 259];
    let mut len = 3usize;
    let mut idx = 0usize;
    while len <= 258 {
        while idx + 1 < 29 && len >= LENGTH_BASE[idx + 1] as usize {
            idx += 1;
        }
        a[len] = idx as u8;
        len += 1;
    }
    a
};

/// Bit writer that emits bits into a byte buffer, LSB-first packing.
struct BitWriter {
    buf: Vec<u8>,
    bitbuf: u32,
    bitcount: u8,
}

impl BitWriter {
    #[inline]
    fn with_zlib_header(capacity: usize) -> Self {
        let mut buf = Vec::with_capacity(capacity);
        buf.push(0x78);
        buf.push(0x9C);
        Self {
            buf,
            bitbuf: 0,
            bitcount: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, bits: u32, n: u8) {
        self.bitbuf |= (bits & ((1u32 << n) - 1)) << self.bitcount;
        self.bitcount += n;
        while self.bitcount >= 8 {
            self.buf.push((self.bitbuf & 0xFF) as u8);
            self.bitbuf >>= 8;
            self.bitcount -= 8;
        }
    }

    #[inline]
    fn write_code(&mut self, packed_rev: u32) {
        self.write_bits(packed_rev >> 8, (packed_rev & 0xFF) as u8);
    }

    #[inline]
    fn write_dist(&mut self, sym: u32) {
        self.write_bits(DIST_CODES_REV[sym as usize], 5);
    }

    #[inline]
    fn flush(&mut self) {
        if self.bitcount > 0 {
            self.buf.push((self.bitbuf & 0xFF) as u8);
            self.bitbuf = 0;
            self.bitcount = 0;
        }
    }
}

/// Find the distance code index for a match distance (1-32768).
/// Returns (symbol, base_distance, extra_bits).
#[inline]
fn distance_code(dist: usize) -> (u32, u16, u8) {
    let d = dist as u16;
    if d <= 4 {
        return ((d - 1) as u32, d, 0);
    }
    // Binary search in DIST_BASE[4..30]
    let mut lo = 4usize;
    let mut hi = 30usize;
    while lo + 1 < hi {
        let mid = (lo + hi) >> 1;
        if DIST_BASE[mid] <= d {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo as u32, DIST_BASE[lo], DIST_EXTRA[lo])
}

/// Compute hash of 3 bytes at position `pos` in `data`.
#[inline]
fn hash3(data: &[u8], pos: usize) -> usize {
    let h = (data[pos] as u32).wrapping_mul(0x9E3779B1)
        ^ ((data[pos + 1] as u32).wrapping_mul(0x85EBCA6B) << 1)
        ^ ((data[pos + 2] as u32).wrapping_mul(0xC2B2AE35) << 2);
    ((h >> (32 - HASH_BITS)) as usize) & HASH_MASK
}

/// Reusable scratch state for `zlib_deflate_with` so repeated per-page
/// compressions avoid allocating and zeroing 256 KB of hash tables every page.
pub struct DeflateScratch {
    head: Vec<i32>,
    prev: Vec<i32>,
    base: usize,
}

impl Default for DeflateScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl DeflateScratch {
    pub fn new() -> Self {
        Self {
            head: vec![-1; HASH_SIZE],
            prev: vec![-1; WINDOW_SIZE],
            base: 0,
        }
    }

    #[inline]
    fn begin(&mut self, data_len: usize) {
        if self.base + data_len + 2 >= i32::MAX as usize {
            self.head.fill(-1);
            self.prev.fill(-1);
            self.base = 0;
        }
    }

    #[inline]
    fn end(&mut self, data_len: usize) {
        self.base += data_len + 1;
    }

    #[inline]
    fn insert(&mut self, data: &[u8], pos: usize) {
        if pos + MIN_MATCH > data.len() {
            return;
        }
        let h = hash3(data, pos);
        let gpos = self.base + pos;
        self.prev[gpos & WINDOW_MASK] = self.head[h];
        self.head[h] = gpos as i32;
    }

    fn find_best_match(&self, data: &[u8], pos: usize) -> Option<(usize, usize)> {
        if pos + MIN_MATCH > data.len() {
            return None;
        }
        let h = hash3(data, pos);
        let max_len = (data.len() - pos).min(MAX_MATCH);
        if max_len < MIN_MATCH {
            return None;
        }

        let base = self.base;
        let gpos = base + pos;
        let limit = base + pos.saturating_sub(WINDOW_SIZE);
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        let mut chain = 0;
        let mut cur = self.head[h];

        while cur >= 0 && chain < MAX_CHAIN {
            let cur_gpos = cur as usize;
            if cur_gpos < limit || cur_gpos >= gpos {
                break;
            }
            let cur_pos = cur_gpos - base;
            let dist = pos - cur_pos;

            if best_len >= MIN_MATCH {
                let check_pos = pos + best_len;
                let check_cur = cur_pos + best_len;
                if check_pos >= data.len() || check_cur >= data.len() {
                    break;
                }
                if data[check_pos] != data[check_cur] {
                    cur = self.prev[cur_gpos & WINDOW_MASK];
                    chain += 1;
                    continue;
                }
            }

            let mut len = 0;
            while len < max_len && data[cur_pos + len] == data[pos + len] {
                len += 1;
            }

            if len > best_len || (len == best_len && dist < best_dist) {
                best_len = len;
                best_dist = dist;
                if best_len >= max_len {
                    break;
                }
            }

            cur = self.prev[cur_gpos & WINDOW_MASK];
            chain += 1;
        }

        if best_len >= MIN_MATCH {
            Some((best_len, best_dist))
        } else {
            None
        }
    }
}

/// Encode data as stored (uncompressed) zlib stream.
fn zlib_stored(data: &[u8], checksum: u32) -> Vec<u8> {
    let blocks = (data.len() / 0xFFFF) + 1;
    let mut out = Vec::with_capacity(2 + data.len() + blocks * 5 + 4);
    out.push(0x78);
    out.push(0x9C);
    let mut i = 0;
    let n = data.len();
    if n == 0 {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    } else {
        while i < n {
            let chunk = (n - i).min(0xFFFF);
            let is_final = i + chunk >= n;
            out.push(if is_final { 0x01 } else { 0x00 });
            let len = chunk as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(&data[i..i + chunk]);
            i += chunk;
        }
    }
    out.extend_from_slice(&checksum.to_be_bytes());
    out
}

/// Wrap `data` in a zlib stream with real DEFLATE compression, reusing `scratch`.
pub fn zlib_deflate_with(data: &[u8], scratch: &mut DeflateScratch) -> Vec<u8> {
    let checksum = adler32(data);
    if data.is_empty() {
        return zlib_stored(data, checksum);
    }

    scratch.begin(data.len());
    let mut writer = BitWriter::with_zlib_header(data.len().min(4096) + 16);

    // Block header: BFINAL=1, BTYPE=01 (fixed Huffman).
    writer.write_bits(0b011, 3);

    let n = data.len();
    let warmup = (MIN_MATCH - 1).min(n);
    for i in 0..warmup {
        writer.write_code(FIXED_CODES_REV[data[i] as usize]);
        scratch.insert(data, i);
    }
    let mut pos = warmup;

    while pos < n {
        match scratch.find_best_match(data, pos) {
            Some((len, dist)) => {
                let lidx = LEN_INDEX[len] as usize;
                let sym = 257 + lidx;
                let base = LENGTH_BASE[lidx];
                let extra_bits = LENGTH_EXTRA[lidx];
                writer.write_code(FIXED_CODES_REV[sym]);
                if extra_bits > 0 {
                    writer.write_bits((len - base as usize) as u32, extra_bits);
                }
                let (dsym, dbase, dextra) = distance_code(dist);
                writer.write_dist(dsym);
                if dextra > 0 {
                    writer.write_bits((dist - dbase as usize) as u32, dextra);
                }

                for i in 0..len {
                    scratch.insert(data, pos + i);
                }
                pos += len;
            }
            None => {
                writer.write_code(FIXED_CODES_REV[data[pos] as usize]);
                scratch.insert(data, pos);
                pos += 1;
            }
        }
    }

    // End of block (symbol 256).
    writer.write_code(FIXED_CODES_REV[256]);
    writer.flush();
    scratch.end(data.len());

    let stored_payload_len = n + (n / 0xFFFF + 1) * 5;
    if writer.buf.len() - 2 < stored_payload_len {
        writer.buf.extend_from_slice(&checksum.to_be_bytes());
        writer.buf
    } else {
        zlib_stored(data, checksum)
    }
}

/// Wrap `data` in a zlib stream with real DEFLATE compression.
/// Falls back to stored blocks if compression doesn't reduce size.
pub fn zlib_deflate(data: &[u8]) -> Vec<u8> {
    let mut scratch = DeflateScratch::new();
    zlib_deflate_with(data, &mut scratch)
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    const NMAX: usize = 5552;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(NMAX) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty() {
        let result = zlib_deflate(&[]);
        // zlib header + empty stored block + adler32
        assert_eq!(&result[..2], &[0x78, 0x9C]);
    }

    #[test]
    fn test_simple_text() {
        let input = b"BT /F1 12 Tf 100 700 Td (Hello World) Tj ET".repeat(50);
        let compressed = zlib_deflate(&input);
        assert!(compressed.len() < input.len());
    }

    #[test]
    fn test_scratch_reuse_matches_fresh() {
        let mut scratch = DeflateScratch::new();
        let a = b"BT /F1 12 Tf 100 700 Td (Page 1) Tj ET".repeat(20);
        let b = b"BT /F1 12 Tf 100 700 Td (Page 2 different content) Tj ET".repeat(20);
        let r1 = zlib_deflate_with(&a, &mut scratch);
        let r2 = zlib_deflate_with(&b, &mut scratch);
        assert_eq!(r1, zlib_deflate(&a));
        assert_eq!(r2, zlib_deflate(&b));
    }
}
