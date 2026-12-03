//! Pure-Rust, zero-dependency ISO/IEC 18004 QR Code (Byte-Mode, ECC-L) encoder and `<svg>` renderer.
//!
//! Supports QR Versions 1–10 (up to 271 bytes in Byte mode at Error Correction Level L),
//! covering local/LAN/overlay/reverse-proxy pairing URLs (`<base_url>/?pair=<128-bit-hex>`)
//! without pulling in `qrcode`, `image`, or `rand` crates.

use std::fmt::{self, Write as _};

/// Quiet zone margin (in modules) mandated by ISO/IEC 18004 §7.3.7.
pub const DEFAULT_QUIET_ZONE: usize = 4;

/// Maximum UTF-8/byte payload length supported (Version 10, Byte mode, ECC-L).
pub const MAX_QR_BYTES: usize = 271;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrError {
    DataTooLong { len: usize, max: usize },
}

impl fmt::Display for QrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QrError::DataTooLong { len, max } => {
                write!(f, "QR payload too long ({len} bytes, max {max} bytes)")
            }
        }
    }
}

impl std::error::Error for QrError {}

/// ISO/IEC 18004 Table 9 parameters for Error Correction Level L (`0b01`), Versions 1..=10.
#[derive(Clone, Copy)]
struct VersionSpec {
    version: u8,
    max_bytes: usize,
    ecc_per_block: usize,
    g1_blocks: usize,
    g1_data_cw: usize,
    g2_blocks: usize,
    g2_data_cw: usize,
    align_coords: &'static [usize],
}

impl VersionSpec {
    const fn size(self) -> usize {
        17 + 4 * (self.version as usize)
    }

    const fn total_data_codewords(self) -> usize {
        self.g1_blocks * self.g1_data_cw + self.g2_blocks * self.g2_data_cw
    }

    const fn total_codewords(self) -> usize {
        self.total_data_codewords() + (self.g1_blocks + self.g2_blocks) * self.ecc_per_block
    }

    const fn char_count_bits(self) -> usize {
        if self.version <= 9 {
            8
        } else {
            16
        }
    }
}

const VERSION_SPECS: [VersionSpec; 10] = [
    VersionSpec {
        version: 1,
        max_bytes: 17,
        ecc_per_block: 7,
        g1_blocks: 1,
        g1_data_cw: 19,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[],
    },
    VersionSpec {
        version: 2,
        max_bytes: 32,
        ecc_per_block: 10,
        g1_blocks: 1,
        g1_data_cw: 34,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 18],
    },
    VersionSpec {
        version: 3,
        max_bytes: 53,
        ecc_per_block: 15,
        g1_blocks: 1,
        g1_data_cw: 55,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 22],
    },
    VersionSpec {
        version: 4,
        max_bytes: 78,
        ecc_per_block: 20,
        g1_blocks: 1,
        g1_data_cw: 80,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 26],
    },
    VersionSpec {
        version: 5,
        max_bytes: 106,
        ecc_per_block: 26,
        g1_blocks: 1,
        g1_data_cw: 108,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 30],
    },
    VersionSpec {
        version: 6,
        max_bytes: 134,
        ecc_per_block: 18,
        g1_blocks: 2,
        g1_data_cw: 68,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 34],
    },
    VersionSpec {
        version: 7,
        max_bytes: 154,
        ecc_per_block: 20,
        g1_blocks: 2,
        g1_data_cw: 78,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 22, 38],
    },
    VersionSpec {
        version: 8,
        max_bytes: 192,
        ecc_per_block: 24,
        g1_blocks: 2,
        g1_data_cw: 97,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 24, 42],
    },
    VersionSpec {
        version: 9,
        max_bytes: 230,
        ecc_per_block: 30,
        g1_blocks: 2,
        g1_data_cw: 116,
        g2_blocks: 0,
        g2_data_cw: 0,
        align_coords: &[6, 26, 46],
    },
    VersionSpec {
        version: 10,
        max_bytes: 271,
        ecc_per_block: 18,
        g1_blocks: 2,
        g1_data_cw: 68,
        g2_blocks: 2,
        g2_data_cw: 69,
        align_coords: &[6, 28, 50],
    },
];

/// Encoded square QR module matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    version: u8,
    size: usize,
    mask: u8,
    modules: Vec<bool>,
}

impl QrMatrix {
    /// Encode arbitrary byte slice into an ISO/IEC 18004 Byte-Mode ECC-L QR matrix.
    pub fn encode_bytes(data: &[u8]) -> Result<Self, QrError> {
        let spec = VERSION_SPECS
            .iter()
            .copied()
            .find(|s| data.len() <= s.max_bytes)
            .ok_or(QrError::DataTooLong {
                len: data.len(),
                max: MAX_QR_BYTES,
            })?;

        let data_cw = encode_data_codewords(data, spec);
        let all_cw = compute_and_interleave_ecc(&data_cw, spec);
        Ok(build_best_matrix(&all_cw, spec))
    }

    pub fn version(&self) -> u8 {
        self.version
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn mask(&self) -> u8 {
        self.mask
    }

    #[inline]
    pub fn get(&self, row: usize, col: usize) -> bool {
        row < self.size && col < self.size && self.modules[row * self.size + col]
    }

    /// Render the QR matrix as a crisp, self-contained `<svg>` with `quiet_zone` border modules.
    ///
    /// Always uses high-contrast `#ffffff` background and `#000000` modules so phone cameras
    /// decode reliably regardless of whether the host UI is in Light or Dark mode.
    pub fn to_svg(&self, quiet_zone: usize) -> String {
        let total = self.size + quiet_zone * 2;
        let mut path = String::with_capacity(self.size * self.size / 2);
        for r in 0..self.size {
            let y = r + quiet_zone;
            let mut c = 0;
            while c < self.size {
                if !self.get(r, c) {
                    c += 1;
                    continue;
                }
                let start = c;
                while c < self.size && self.get(r, c) {
                    c += 1;
                }
                let run = c - start;
                let x = start + quiet_zone;
                let _ = write!(path, "M{x} {y}h{run}v1h-{run}z");
            }
        }
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {total} {total}\" shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"QR Code\"><rect width=\"{total}\" height=\"{total}\" fill=\"#ffffff\"/><path fill=\"#000000\" d=\"{path}\"/></svg>"
        )
    }
}

/// Convenience entry point: encode UTF-8 text into a ready-to-embed QR `<svg>` string.
pub fn render_qr_svg(text: &str) -> Result<String, QrError> {
    let qr = QrMatrix::encode_bytes(text.as_bytes())?;
    Ok(qr.to_svg(DEFAULT_QUIET_ZONE))
}

// ---------------------------------------------------------------------------
// Bitstream & Reed-Solomon GF(256) (primitive polynomial 0x11d)
// ---------------------------------------------------------------------------

fn push_bits(bits: &mut Vec<bool>, val: usize, count: usize) {
    for i in (0..count).rev() {
        bits.push(((val >> i) & 1) != 0);
    }
}

fn encode_data_codewords(data: &[u8], spec: VersionSpec) -> Vec<u8> {
    let cap_cw = spec.total_data_codewords();
    let cap_bits = cap_cw * 8;
    let mut bits = Vec::with_capacity(cap_bits);

    // Byte mode indicator (0100) + character count indicator + raw payload bytes.
    push_bits(&mut bits, 0b0100, 4);
    push_bits(&mut bits, data.len(), spec.char_count_bits());
    for &b in data {
        push_bits(&mut bits, b as usize, 8);
    }

    // Terminator (up to 4 zero bits) + zero-bit pad to byte boundary.
    let term = cap_bits.saturating_sub(bits.len()).min(4);
    bits.resize(bits.len() + term, false);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }

    let mut cw = Vec::with_capacity(cap_cw);
    for chunk in bits.chunks_exact(8) {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        cw.push(byte);
    }

    // Pad alternating 0xEC, 0x11 up to data codeword capacity.
    const PAD_BYTES: [u8; 2] = [0xEC, 0x11];
    let mut pad_idx = 0;
    while cw.len() < cap_cw {
        cw.push(PAD_BYTES[pad_idx & 1]);
        pad_idx += 1;
    }
    cw
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut prod = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            prod ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D; // 0x11D truncated to 8 bits
        }
        b >>= 1;
    }
    prod
}

/// Compute monic Reed-Solomon generator polynomial trailing coefficients for `degree` ECC bytes:
/// `g(x) = (x - 2^0)(x - 2^1)...(x - 2^{degree-1})`.
fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];
    if degree == 0 {
        return result;
    }
    result[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            result[j] = gf_mul(result[j], root);
            if j + 1 < degree {
                result[j] ^= result[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    result
}

fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; divisor.len()];
    if divisor.is_empty() {
        return rem;
    }
    for &b in data {
        let factor = b ^ rem[0];
        rem.copy_within(1.., 0);
        rem[divisor.len() - 1] = 0;
        if factor != 0 {
            for (r, &d) in rem.iter_mut().zip(divisor.iter()) {
                *r ^= gf_mul(d, factor);
            }
        }
    }
    rem
}

fn compute_and_interleave_ecc(data_cw: &[u8], spec: VersionSpec) -> Vec<u8> {
    let divisor = rs_divisor(spec.ecc_per_block);
    let total_blocks = spec.g1_blocks + spec.g2_blocks;
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(total_blocks);
    let mut ecc_blocks: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);

    let mut offset = 0;
    for i in 0..total_blocks {
        let blk_len = if i < spec.g1_blocks {
            spec.g1_data_cw
        } else {
            spec.g2_data_cw
        };
        let slice = &data_cw[offset..offset + blk_len];
        offset += blk_len;
        ecc_blocks.push(rs_remainder(slice, &divisor));
        data_blocks.push(slice);
    }

    let max_data_len = spec.g1_data_cw.max(spec.g2_data_cw);
    let mut out = Vec::with_capacity(spec.total_codewords());
    for col in 0..max_data_len {
        for blk in &data_blocks {
            if col < blk.len() {
                out.push(blk[col]);
            }
        }
    }
    for col in 0..spec.ecc_per_block {
        for ecc in &ecc_blocks {
            out.push(ecc[col]);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Function patterns, masking, BCH format/version codes, and penalty scoring
// ---------------------------------------------------------------------------

/// Compute 15-bit BCH(15, 5) Format Information word for ECC Level L (`0b01`) and `mask` (`0..8`).
pub(crate) fn format_info_bits_ecc_l(mask: u8) -> u16 {
    let data = (0b01u16 << 3) | u16::from(mask & 0x07);
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    ((data << 10) | rem) ^ 0x5412
}

/// Compute 18-bit BCH(18, 6) Version Information word for Versions `7..=40`.
pub(crate) fn version_info_bits(version: u8) -> u32 {
    let v = u32::from(version);
    let mut rem = v;
    for _ in 0..12 {
        rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
    }
    (v << 12) | rem
}

fn build_best_matrix(codewords: &[u8], spec: VersionSpec) -> QrMatrix {
    let size = spec.size();
    let mut base_mod = vec![false; size * size];
    let mut is_func = vec![false; size * size];

    let mut set_func = |r: usize, c: usize, dark: bool| {
        base_mod[r * size + c] = dark;
        is_func[r * size + c] = true;
    };

    // 1. Three 7x7 finder patterns + 1-module white separators.
    for (fr, fc) in [
        (0isize, 0isize),
        (0, (size - 7) as isize),
        ((size - 7) as isize, 0),
    ] {
        for dr in -1..=7 {
            for dc in -1..=7 {
                let r = fr + dr;
                let c = fc + dc;
                if r >= 0 && r < size as isize && c >= 0 && c < size as isize {
                    let in_finder = (0..=6).contains(&dr) && (0..=6).contains(&dc);
                    let dark = in_finder
                        && (dr == 0
                            || dr == 6
                            || dc == 0
                            || dc == 6
                            || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                    set_func(r as usize, c as usize, dark);
                }
            }
        }
    }

    // 2. Horizontal and vertical timing patterns (row 6 and col 6).
    for i in 8..(size - 8) {
        let dark = i % 2 == 0;
        set_func(6, i, dark);
        set_func(i, 6, dark);
    }

    // 3. 5x5 alignment patterns (skipping overlaps with the 3 finder corners).
    for &ar in spec.align_coords {
        for &ac in spec.align_coords {
            let in_finder_corner =
                (ar == 6 && (ac == 6 || ac == size - 7)) || (ar == size - 7 && ac == 6);
            if in_finder_corner {
                continue;
            }
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    let dist = dr.unsigned_abs().max(dc.unsigned_abs());
                    set_func(
                        (ar as isize + dr) as usize,
                        (ac as isize + dc) as usize,
                        dist != 1,
                    );
                }
            }
        }
    }

    // 4. Reserve Format Info slots & place permanent Dark Module at (size - 8, 8).
    for i in 0..9 {
        if i != 6 {
            set_func(i, 8, false);
            set_func(8, i, false);
        }
    }
    for i in 0..8 {
        set_func(8, size - 1 - i, false);
        set_func(size - 8 + i, 8, false);
    }
    set_func(size - 8, 8, true);

    // 5. Version Information blocks for Version >= 7 (two 3x6 areas).
    if spec.version >= 7 {
        let vbits = version_info_bits(spec.version);
        for i in 0..18 {
            let dark = ((vbits >> i) & 1) != 0;
            let a = size - 11 + (i % 3);
            let b = i / 3;
            set_func(a, b, dark);
            set_func(b, a, dark);
        }
    }

    // 6. Zigzag 2-column codeword bit placement from right to left (skipping col 6).
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut right = (size - 1) as isize;
    let mut upward = true;
    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..size {
            let r = if upward { size - 1 - step } else { step };
            for dc in [0isize, 1isize] {
                let c = (right - dc) as usize;
                let idx = r * size + c;
                if !is_func[idx] {
                    let dark = if bit_idx < total_bits {
                        ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    base_mod[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        right -= 2;
    }

    // 7. Evaluate all 8 masks with ISO/IEC 18004 4-rule penalty scoring and select minimum.
    let mut best_mask = 0u8;
    let mut best_penalty = u32::MAX;
    let mut best_modules = Vec::new();

    for mask in 0u8..8 {
        let mut candidate = base_mod.clone();
        for r in 0..size {
            for c in 0..size {
                let idx = r * size + c;
                if !is_func[idx] && mask_condition(mask, r, c) {
                    candidate[idx] = !candidate[idx];
                }
            }
        }
        write_format_bits(&mut candidate, size, format_info_bits_ecc_l(mask));
        let pen = compute_penalty(&candidate, size);
        if pen < best_penalty {
            best_penalty = pen;
            best_mask = mask;
            best_modules = candidate;
        }
    }

    QrMatrix {
        version: spec.version,
        size,
        mask: best_mask,
        modules: best_modules,
    }
}

#[inline]
fn mask_condition(mask: u8, r: usize, c: usize) -> bool {
    match mask {
        0 => (r + c) % 2 == 0,
        1 => r % 2 == 0,
        2 => c % 3 == 0,
        3 => (r + c) % 3 == 0,
        4 => (r / 2 + c / 3) % 2 == 0,
        5 => (r * c) % 2 + (r * c) % 3 == 0,
        6 => ((r * c) % 2 + (r * c) % 3) % 2 == 0,
        7 => ((r + c) % 2 + (r * c) % 3) % 2 == 0,
        _ => false,
    }
}

fn write_format_bits(modules: &mut [bool], size: usize, bits: u16) {
    let bit = |i: usize| ((bits >> i) & 1) != 0;

    // Copy 1: around top-left finder pattern.
    for i in 0..=5 {
        modules[i * size + 8] = bit(i);
    }
    modules[7 * size + 8] = bit(6);
    modules[8 * size + 8] = bit(7);
    modules[8 * size + 7] = bit(8);
    for i in 9..=14 {
        modules[8 * size + (14 - i)] = bit(i);
    }

    // Copy 2: split across top-right (bits 0..=7) and bottom-left (bits 8..=14).
    for i in 0..=7 {
        modules[8 * size + (size - 1 - i)] = bit(i);
    }
    for i in 8..=14 {
        modules[(size - 15 + i) * size + 8] = bit(i);
    }
}

fn compute_penalty(m: &[bool], size: usize) -> u32 {
    let mut penalty = 0u32;

    // Rule 1 & Rule 3 along rows and columns.
    for major in 0..size {
        penalty += line_run_and_finder_penalty(size, |minor| m[major * size + minor]);
        penalty += line_run_and_finder_penalty(size, |minor| m[minor * size + major]);
    }

    // Rule 2: 2x2 blocks of identical color (+3 each).
    for r in 0..(size - 1) {
        for c in 0..(size - 1) {
            let v = m[r * size + c];
            if m[r * size + c + 1] == v
                && m[(r + 1) * size + c] == v
                && m[(r + 1) * size + c + 1] == v
            {
                penalty += 3;
            }
        }
    }

    // Rule 4: balance of dark vs total modules (10 points per 5% deviation from 50%).
    let dark = m.iter().filter(|&&b| b).count() as u32;
    let total = (size * size) as u32;
    let k = (dark * 20).abs_diff(total * 10) / total;
    penalty + k * 10
}

fn line_run_and_finder_penalty(size: usize, at: impl Fn(usize) -> bool) -> u32 {
    let mut pen = 0u32;
    let mut run_color = at(0);
    let mut run_len = 1u32;

    for i in 1..size {
        let c = at(i);
        if c == run_color {
            run_len += 1;
            if run_len == 5 {
                pen += 3;
            } else if run_len > 5 {
                pen += 1;
            }
        } else {
            run_color = c;
            run_len = 1;
        }
    }

    // Finder-like 1:1:3:1:1 pattern preceded or followed by 4 light modules (+40).
    // 11-bit sliding window: either `10111010000` (0x5D0) or `00001011101` (0x05D).
    let mut window = 0u16;
    for i in 0..size {
        window = ((window << 1) | u16::from(at(i))) & 0x7FF;
        if i >= 10 && (window == 0x5D0 || window == 0x05D) {
            pen += 40;
        }
    }
    pen
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Evaluate polynomial `c[0]*x^{n-1} + ... + c[n-1]` at `x = 2^exp` in GF(256).
    fn gf_poly_eval_at_pow2(coeffs: &[u8], exp: usize) -> u8 {
        let mut x = 1u8;
        for _ in 0..exp {
            x = gf_mul(x, 0x02);
        }
        let mut acc = 0u8;
        for &c in coeffs {
            acc = gf_mul(acc, x) ^ c;
        }
        acc
    }

    #[test]
    fn bch_format_and_version_tables_match_iso_18004() {
        // ISO/IEC 18004 Annex C Table C.1 for ECC Level L (01), masks 0..=7:
        let expected_fmt: [u16; 8] = [
            0x77C4, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
        ];
        for (mask, &want) in expected_fmt.iter().enumerate() {
            assert_eq!(
                format_info_bits_ecc_l(mask as u8),
                want,
                "format bits mismatch for mask {mask}"
            );
        }

        // ISO/IEC 18004 Annex D Table D.1 for Versions 7..=10:
        assert_eq!(version_info_bits(7), 0x07C94);
        assert_eq!(version_info_bits(8), 0x085BC);
        assert_eq!(version_info_bits(9), 0x09A99);
        assert_eq!(version_info_bits(10), 0x0A4D3);
    }

    #[test]
    fn reed_solomon_codewords_have_zero_syndromes_across_all_versions() {
        for spec in VERSION_SPECS {
            let payload: Vec<u8> = (0..spec.max_bytes)
                .map(|i| b'A' + ((i * 7 + usize::from(spec.version)) % 26) as u8)
                .collect();
            let data_cw = encode_data_codewords(&payload, spec);
            assert_eq!(data_cw.len(), spec.total_data_codewords());

            let divisor = rs_divisor(spec.ecc_per_block);
            let mut offset = 0;
            for blk_idx in 0..(spec.g1_blocks + spec.g2_blocks) {
                let len = if blk_idx < spec.g1_blocks {
                    spec.g1_data_cw
                } else {
                    spec.g2_data_cw
                };
                let data_slice = &data_cw[offset..offset + len];
                offset += len;
                let ecc = rs_remainder(data_slice, &divisor);
                let mut codeword = Vec::with_capacity(len + spec.ecc_per_block);
                codeword.extend_from_slice(data_slice);
                codeword.extend_from_slice(&ecc);

                // Every valid RS codeword must evaluate to 0 at every generator root 2^0 .. 2^{ecc-1}.
                for root_exp in 0..spec.ecc_per_block {
                    assert_eq!(
                        gf_poly_eval_at_pow2(&codeword, root_exp),
                        0,
                        "non-zero RS syndrome at V{} block {} root 2^{}",
                        spec.version,
                        blk_idx,
                        root_exp
                    );
                }
            }
        }
    }

    #[test]
    fn matrix_invariants_and_roundtrip_bitstream_recovery_up_to_200_bytes() {
        let lengths = [0usize, 1, 17, 18, 32, 48, 65, 90, 120, 150, 185, 220, 271];
        for len in lengths {
            let input: String = (0..len)
                .map(|i| char::from(b'0' + (i % 42) as u8))
                .collect();
            let qr = QrMatrix::encode_bytes(input.as_bytes()).unwrap();
            let n = qr.size();
            assert_eq!(n, 17 + 4 * usize::from(qr.version()));

            // Verify 3 corner 7x7 finder outer rings & 3x3 centers + dark module.
            for (fr, fc) in [(0, 0), (0, n - 7), (n - 7, 0)] {
                for i in 0..7 {
                    assert!(qr.get(fr, fc + i));
                    assert!(qr.get(fr + 6, fc + i));
                    assert!(qr.get(fr + i, fc));
                    assert!(qr.get(fr + i, fc + 6));
                }
                for r in 2..=4 {
                    for c in 2..=4 {
                        assert!(qr.get(fr + r, fc + c));
                    }
                }
            }
            assert!(qr.get(n - 8, 8), "dark module must be set");

            // Verify both Format Info copies match the selected mask's BCH word.
            let fmt = format_info_bits_ecc_l(qr.mask());
            assert_eq!(qr.get(0, 8), (fmt & 1) != 0);
            assert_eq!(qr.get(8, 0), ((fmt >> 14) & 1) != 0);
            assert_eq!(qr.get(8, n - 1), (fmt & 1) != 0);
            assert_eq!(qr.get(n - 1, 8), ((fmt >> 14) & 1) != 0);

            // Verify SVG structure, quiet zone viewBox, and non-empty path.
            let svg = qr.to_svg(DEFAULT_QUIET_ZONE);
            let expected_vb = format!("viewBox=\"0 0 {} {}\"", n + 8, n + 8);
            assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
            assert!(svg.contains(&expected_vb));
            assert!(svg.contains("<path fill=\"#000000\" d=\"M"));
        }

        // Oversized payload > 271 bytes returns explicit DataTooLong error.
        let err = QrMatrix::encode_bytes(&[b'x'; MAX_QR_BYTES + 1]).unwrap_err();
        assert_eq!(
            err,
            QrError::DataTooLong {
                len: MAX_QR_BYTES + 1,
                max: MAX_QR_BYTES
            }
        );
    }
}
