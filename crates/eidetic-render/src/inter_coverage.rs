//! The code points the bundled `fonts/InterVariable.woff2` maps to a glyph
//! (its `cmap`), as sorted inclusive ranges. Text an effect draws must stay
//! inside them: anything else makes Chrome fall back to a system font, which
//! differs between machines. The test below rebuilds the table from the
//! font itself (with Node, which can unpack WOFF2's Brotli) and prints the
//! replacement when they disagree.

#[rustfmt::skip]
pub(crate) const COVERAGE: &[(u32, u32)] = &[
    (0x0000, 0x0000), (0x0020, 0x007E), (0x00A0, 0x00AC), (0x00AE, 0x0148), (0x014A, 0x01C3),
    (0x01C5, 0x0254), (0x0256, 0x027B), (0x027E, 0x0284), (0x0286, 0x0290), (0x0292, 0x02A4),
    (0x02A6, 0x0304), (0x0306, 0x030A), (0x030C, 0x030C), (0x030F, 0x030F), (0x0313, 0x0313),
    (0x0315, 0x0315), (0x031B, 0x031B), (0x0323, 0x0323), (0x0326, 0x0328), (0x032C, 0x032C),
    (0x0337, 0x0338), (0x0342, 0x0343), (0x0346, 0x036F), (0x0374, 0x0376), (0x037A, 0x037F),
    (0x0384, 0x038A), (0x038C, 0x038C), (0x038E, 0x03A1), (0x03A3, 0x03D7), (0x03DC, 0x03DD),
    (0x03F0, 0x03F6), (0x03F9, 0x03FA), (0x03FC, 0x0479), (0x0480, 0x049D), (0x04A0, 0x04FF),
    (0x052F, 0x052F), (0x0E3F, 0x0E3F), (0x1D00, 0x1D00), (0x1D0D, 0x1D0D), (0x1D1B, 0x1D1B),
    (0x1D43, 0x1D43), (0x1D47, 0x1D49), (0x1D4D, 0x1D4D), (0x1D4F, 0x1D50), (0x1D52, 0x1D52),
    (0x1D56, 0x1D58), (0x1D5B, 0x1D5B), (0x1D62, 0x1D65), (0x1D9C, 0x1D9C), (0x1DA0, 0x1DA0),
    (0x1DBB, 0x1DBB), (0x1DBF, 0x1DF5), (0x1DFC, 0x1E9B), (0x1E9D, 0x1F15), (0x1F18, 0x1F1D),
    (0x1F20, 0x1F45), (0x1F48, 0x1F4D), (0x1F50, 0x1F57), (0x1F59, 0x1F59), (0x1F5B, 0x1F5B),
    (0x1F5D, 0x1F5D), (0x1F5F, 0x1F7D), (0x1F80, 0x1FB4), (0x1FB6, 0x1FC4), (0x1FC6, 0x1FD3),
    (0x1FD6, 0x1FDB), (0x1FDD, 0x1FEF), (0x1FF2, 0x1FF4), (0x1FF6, 0x1FFE), (0x2000, 0x200B),
    (0x2010, 0x2027), (0x202F, 0x2055), (0x2057, 0x2057), (0x205F, 0x205F), (0x2070, 0x2071),
    (0x2074, 0x208E), (0x2090, 0x209C), (0x20A0, 0x20AF), (0x20B1, 0x20B5), (0x20B8, 0x20BA),
    (0x20BC, 0x20C0), (0x20DB, 0x20DE), (0x20E8, 0x20E8), (0x20F0, 0x20F0), (0x2100, 0x2101),
    (0x2103, 0x2103), (0x2105, 0x2106), (0x2109, 0x2109), (0x2113, 0x2113), (0x2116, 0x2117),
    (0x211E, 0x2122), (0x2126, 0x2126), (0x212A, 0x212B), (0x212E, 0x212E), (0x2132, 0x2132),
    (0x213B, 0x213B), (0x214D, 0x214D), (0x2150, 0x217F), (0x2183, 0x2186), (0x2189, 0x2189),
    (0x2190, 0x2199), (0x21A9, 0x21AA), (0x21B0, 0x21B1), (0x21B3, 0x21B5), (0x21BA, 0x21BB),
    (0x21D0, 0x21D0), (0x21D2, 0x21D2), (0x21D4, 0x21D4), (0x21DE, 0x21DF), (0x21E4, 0x21E5),
    (0x21E7, 0x21E7), (0x21EA, 0x21EA), (0x2202, 0x2202), (0x2205, 0x2206), (0x220F, 0x220F),
    (0x2211, 0x2212), (0x221A, 0x221A), (0x221E, 0x221E), (0x222B, 0x222B), (0x2236, 0x2236),
    (0x2248, 0x2248), (0x2260, 0x2260), (0x2264, 0x2265), (0x2295, 0x2298), (0x2303, 0x2305),
    (0x2318, 0x2318), (0x2325, 0x2327), (0x232B, 0x232B), (0x2380, 0x2380), (0x2387, 0x2387),
    (0x238B, 0x238B), (0x23CE, 0x23CF), (0x2423, 0x2423), (0x2460, 0x2468), (0x24B6, 0x24CF),
    (0x24EA, 0x24EA), (0x25A0, 0x25A2), (0x25AA, 0x25AA), (0x25B2, 0x25B3), (0x25B6, 0x25B7),
    (0x25BA, 0x25BD), (0x25C0, 0x25C1), (0x25C4, 0x25C7), (0x25CA, 0x25CB), (0x25CF, 0x25CF),
    (0x25E6, 0x25E6), (0x25EF, 0x25EF), (0x2600, 0x2600), (0x2605, 0x2606), (0x263C, 0x263C),
    (0x2661, 0x2661), (0x2665, 0x2665), (0x266A, 0x266B), (0x26A0, 0x26A0), (0x2713, 0x2713),
    (0x2717, 0x2717), (0x2756, 0x2756), (0x2764, 0x2764), (0x2780, 0x2788), (0x27EF, 0x27EF),
    (0x27F5, 0x27FA), (0x2913, 0x2913), (0x2A38, 0x2A38), (0x2B06, 0x2B06), (0x2B12, 0x2B13),
    (0x2B1C, 0x2B1C), (0x2B24, 0x2B24), (0x2C7C, 0x2C7C), (0x2C7F, 0x2C7F), (0x2DFF, 0x2DFF),
    (0x2E18, 0x2E18), (0xA69F, 0xA69F), (0xA7FF, 0xA7FF), (0xA92E, 0xA92E), (0xE000, 0xE000),
    (0xE002, 0xE05E), (0xE06A, 0xE0BD), (0xE0C8, 0xE0CC), (0xE0DC, 0xE0E6), (0xE0F3, 0xE0F5),
    (0xE106, 0xE106), (0xE109, 0xE10A), (0xE10C, 0xE10F), (0xE111, 0xE113), (0xE117, 0xE118),
    (0xE121, 0xE122), (0xE124, 0xE124), (0xE12A, 0xE15E), (0xE163, 0xE163), (0xE1C3, 0xE1C3),
    (0xE1D2, 0xE1DF), (0xE1E1, 0xE2DC), (0xEE01, 0xEE07), (0xEE09, 0xEE0A), (0xEE0C, 0xEE12),
    (0xEE14, 0xEE14), (0xEE17, 0xEE17), (0xEE1D, 0xEE45), (0xEE47, 0xEE84), (0xEE87, 0xEED6),
    (0xEED8, 0xEEE1), (0xF6C3, 0xF6C3), (0xFEFF, 0xFEFF), (0x1F12F, 0x1F149),
    (0x1F16A, 0x1F16B), (0x1F850, 0x1F850), (0x1F852, 0x1F852),
];

/// Whether the bundled font draws `c`.
pub(crate) fn covers(c: char) -> bool {
    let c = c as u32;
    COVERAGE
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Reads a WOFF2 font's `cmap` (format 12, else 3/1 format 4) and prints
    /// its code points as Rust range tuples, one line per few ranges.
    const SCAN: &str = r#"import { readFileSync } from 'node:fs';
import { brotliDecompressSync } from 'node:zlib';
const buf = readFileSync(process.argv[2]);
const u16 = (b, o) => b.readUInt16BE(o), u32 = (b, o) => b.readUInt32BE(o);
if (buf.toString('latin1', 0, 4) !== 'wOF2') throw new Error('not woff2');
const numTables = u16(buf, 12), compLen = u32(buf, 20);
let off = 48;
const base128 = () => {
  let v = 0;
  for (let i = 0; i < 5; i++) { const b = buf[off++]; v = v * 128 + (b & 0x7f); if (!(b & 0x80)) return v; }
  throw new Error('bad base128');
};
const tables = [];
for (let i = 0; i < numTables; i++) {
  const flags = buf[off++], idx = flags & 0x3f, ver = (flags >> 6) & 3;
  let tag = idx;
  if (idx === 0x3f) { tag = buf.toString('latin1', off, off + 4); off += 4; }
  const orig = base128();
  const transformed = (idx === 10 || idx === 11) ? ver !== 3 : ver !== 0;
  tables.push({ tag, len: transformed ? base128() : orig });
}
const data = brotliDecompressSync(buf.subarray(off, off + compLen));
let at = 0, cmap = null;
for (const t of tables) { if (t.tag === 0) cmap = data.subarray(at, at + t.len); at += t.len; }
let f12 = null, f4 = null;
for (let i = 0; i < u16(cmap, 2); i++) {
  const p = u16(cmap, 4 + i * 8), e = u16(cmap, 6 + i * 8), o = u32(cmap, 8 + i * 8), f = u16(cmap, o);
  if (f === 12) f12 = o; else if (f === 4 && p === 3 && e === 1) f4 = o;
}
const cps = new Set();
if (f12 !== null) {
  for (let g = 0; g < u32(cmap, f12 + 12); g++) {
    const s = u32(cmap, f12 + 16 + g * 12), e = u32(cmap, f12 + 20 + g * 12);
    for (let c = s; c <= e; c++) cps.add(c);
  }
} else {
  const o = f4, segX2 = u16(cmap, o + 6), ends = o + 14, starts = ends + segX2 + 2;
  const deltas = starts + segX2, ranges = deltas + segX2;
  for (let s = 0; s < segX2 / 2; s++) {
    const end = u16(cmap, ends + 2 * s), start = u16(cmap, starts + 2 * s);
    const delta = u16(cmap, deltas + 2 * s), ro = u16(cmap, ranges + 2 * s);
    for (let c = start; c <= end && c !== 0xffff; c++) {
      let g = ro === 0 ? (c + delta) & 0xffff : u16(cmap, ranges + 2 * s + ro + 2 * (c - start));
      if (ro !== 0 && g) g = (g + delta) & 0xffff;
      if (g) cps.add(c);
    }
  }
}
const out = [];
for (const c of [...cps].sort((a, b) => a - b)) {
  const last = out[out.length - 1];
  if (last && last[1] + 1 === c) last[1] = c; else out.push([c, c]);
}
const hex = c => '0x' + c.toString(16).toUpperCase().padStart(4, '0');
const lines = [];
let line = '   ';
for (const [a, b] of out) {
  const item = ` (${hex(a)}, ${hex(b)}),`;
  if (line.length + item.length > 96) { lines.push(line); line = '   '; }
  line += item;
}
lines.push(line);
console.log(lines.join('\n'));
"#;

    #[test]
    fn the_table_is_the_bundled_fonts_cmap() {
        let dir = tempfile::tempdir().unwrap();
        let js = dir.path().join("scan.mjs");
        std::fs::write(&js, SCAN).unwrap();
        let font =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fonts/InterVariable.woff2");
        let mut cmd = std::process::Command::new("node");
        cmd.arg(&js).arg(&font);
        let out = match eidetic_ingest::subprocess::run(&mut cmd, &js, Duration::from_secs(30)) {
            Ok(out) => out,
            Err(eidetic_ingest::Error::SubprocessFailed { stderr_tail, .. }) => {
                panic!("the cmap scan failed under Node: {stderr_tail}")
            }
            Err(e) => {
                eprintln!("skipping: node did not run: {e}");
                return;
            }
        };
        let text = String::from_utf8(out.stdout).unwrap();
        let scanned: Vec<(u32, u32)> = text
            .split("),")
            .filter_map(|item| {
                let (a, b) = item.trim().trim_start_matches('(').split_once(", ")?;
                let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
                Some((hex(a), hex(b)))
            })
            .collect();
        assert!(scanned.len() > 10, "{text}");
        assert!(
            scanned == COVERAGE,
            "COVERAGE is not the font's cmap; replace it with:\n{text}"
        );
    }

    #[test]
    fn lookups_hit_inside_ranges_only() {
        for c in ['A', 'z', ' ', 'é', 'Ω', 'Ж', '€', '—'] {
            assert!(covers(c), "{c:?}");
        }
        for c in ['क', '中', '😀', '\u{10FFFF}'] {
            assert!(!covers(c), "{c:?}");
        }
    }
}
