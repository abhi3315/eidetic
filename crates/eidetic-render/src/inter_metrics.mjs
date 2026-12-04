import { readFileSync } from 'node:fs';
import { brotliDecompressSync } from 'node:zlib';
const buf = readFileSync(process.argv[2]);
const u8 = (b, o) => b[o], u16 = (b, o) => b.readUInt16BE(o), i16 = (b, o) => b.readInt16BE(o);
const u32 = (b, o) => b.readUInt32BE(o), i32 = (b, o) => b.readInt32BE(o), i8 = (b, o) => b.readInt8(o);
const f2d14 = (b, o) => i16(b, o) / 16384, fixed = (b, o) => i32(b, o) / 65536;
if (buf.toString('latin1', 0, 4) !== 'wOF2') throw new Error('not woff2');
const KNOWN = ['cmap','head','hhea','hmtx','maxp','name','OS/2','post','cvt ','fpgm','glyf','loca','prep','CFF ','VORG','EBDT','EBLC','gasp','hdmx','kern','LTSH','PCLT','VDMX','vhea','vmtx','BASE','GDEF','GPOS','GSUB','EBSC','JSTF','MATH','CBDT','CBLC','COLR','CPAL','SVG ','sbix','acnt','avar','bdat','bloc','bsln','cvar','fdsc','feat','fmtx','fvar','gvar','hsty','just','lcar','mort','morx','opbd','prop','trak','Zapf','Silf','Glat','Gloc','Feat','Sill'];
const numTables = u16(buf, 12), compLen = u32(buf, 20);
let off = 48;
const base128 = () => {
  let v = 0;
  for (let i = 0; i < 5; i++) { const b = buf[off++]; v = v * 128 + (b & 0x7f); if (!(b & 0x80)) return v; }
  throw new Error('bad base128');
};
const dir = [];
for (let i = 0; i < numTables; i++) {
  const flags = buf[off++], idx = flags & 0x3f, ver = (flags >> 6) & 3;
  let tag = KNOWN[idx];
  if (idx === 0x3f) { tag = buf.toString('latin1', off, off + 4); off += 4; }
  const orig = base128();
  const transformed = (idx === 10 || idx === 11) ? ver !== 3 : ver !== 0;
  dir.push({ tag, ver, transformed, len: transformed ? base128() : orig });
}
const data = brotliDecompressSync(buf.subarray(off, off + compLen));
const T = {};
let at = 0;
for (const t of dir) { T[t.tag] = { ...t, b: data.subarray(at, at + t.len) }; at += t.len; }
const need = tag => { if (!T[tag]) throw new Error(`the font has no ${tag} table`); return T[tag].b; };

const upm = u16(need('head'), 18);
const numH = u16(need('hhea'), 34);
const numGlyphs = u16(need('maxp'), 4);

// hmtx: plain longHorMetrics (null transform) or WOFF2's transformed form,
// whose advanceWidth[numberOfHMetrics] follows a flags byte.
const hm = T.hmtx;
if (!hm) throw new Error('the font has no hmtx table');
let advance;
if (!hm.transformed) advance = g => u16(hm.b, 4 * Math.min(g, numH - 1));
else if (hm.ver === 1) advance = g => u16(hm.b, 1 + 2 * Math.min(g, numH - 1));
else throw new Error(`hmtx has transform version ${hm.ver}`);

// fvar: the axes and their order, for the variation coordinates.
const fv = need('fvar');
const axes = [];
for (let a = 0; a < u16(fv, 8); a++) {
  const o = u16(fv, 4) + a * u16(fv, 10);
  axes.push({ tag: fv.toString('latin1', o, o + 4), min: fixed(fv, o + 4), def: fixed(fv, o + 8), max: fixed(fv, o + 12) });
}
const want = { wght: [100, 400, 900], opsz: [14, 14, 32] };
for (const [tag, [min, def, max]] of Object.entries(want)) {
  const a = axes.find(x => x.tag === tag);
  if (!a || a.min !== min || a.def !== def || a.max !== max)
    throw new Error(`fvar axis ${tag} is ${JSON.stringify(a)}; expected ${min}-${max}, default ${def}`);
}
if (axes.length !== 2) throw new Error(`fvar has ${axes.length} axes; expected wght and opsz`);
// The heavy instance (wght 900, opsz 32): both axes at their maximum, which
// avar always maps to 1.
const heavy = axes.map(() => 1);

// An ItemVariationStore at `o` in `b`: delta(outer, inner) at `coords`.
const store = (b, o) => {
  const regions = o + u32(b, o + 2), axisCount = u16(b, regions), regionCount = u16(b, regions + 2);
  if (axisCount !== axes.length) throw new Error('variation regions do not match fvar');
  const scalar = (r, coords) => {
    let s = 1;
    for (let a = 0; a < axisCount; a++) {
      const p = regions + 4 + (r * axisCount + a) * 6;
      const start = f2d14(b, p), peak = f2d14(b, p + 2), end = f2d14(b, p + 4), c = coords[a];
      if (start > peak || peak > end || (start < 0 && end > 0 && peak !== 0) || peak === 0) continue;
      if (c < start || c > end) return 0;
      if (c === peak) continue;
      s *= c < peak ? (c - start) / (peak - start) : (end - c) / (end - peak);
    }
    return s;
  };
  const datas = [];
  for (let d = 0; d < u16(b, o + 6); d++) datas.push(o + u32(b, o + 8 + 4 * d));
  return (outer, inner, coords) => {
    const d = datas[outer], items = u16(b, d), wordRaw = u16(b, d + 2), n = u16(b, d + 4);
    if (inner >= items) throw new Error(`delta set ${outer}/${inner} out of range`);
    const long = (wordRaw & 0x8000) !== 0, words = wordRaw & 0x7fff;
    const wide = long ? 4 : 2, narrow = long ? 2 : 1;
    const rowLen = words * wide + (n - words) * narrow;
    let p = d + 6 + 2 * n + inner * rowLen, sum = 0;
    for (let k = 0; k < n; k++) {
      const r = u16(b, d + 6 + 2 * k);
      let v;
      if (k < words) { v = long ? i32(b, p) : i16(b, p); p += wide; }
      else { v = long ? i16(b, p) : i8(b, p); p += narrow; }
      if (r >= regionCount) throw new Error('region index out of range');
      sum += v * scalar(r, coords);
    }
    return sum;
  };
};

// HVAR: the advance deltas, through its DeltaSetIndexMap (or the glyph id).
const hv = T.HVAR?.b;
if (!hv) throw new Error('the font has no HVAR table, so heavy advances need gvar phantom points, which this script does not read');
const hvStore = store(hv, u32(hv, 4));
const mapOff = u32(hv, 8);
const mapIndex = g => {
  if (mapOff === 0) return [0, g];
  const fmt = u8(hv, mapOff), ef = u8(hv, mapOff + 1);
  const count = fmt === 0 ? u16(hv, mapOff + 2) : u32(hv, mapOff + 2);
  const dataAt = mapOff + (fmt === 0 ? 4 : 6), size = ((ef & 0x30) >> 4) + 1, innerBits = (ef & 0x0f) + 1;
  const i = Math.min(g, count - 1);
  let e = 0;
  for (let k = 0; k < size; k++) e = e * 256 + u8(hv, dataAt + i * size + k);
  return [Math.floor(e / 2 ** innerBits), e & (2 ** innerBits - 1)];
};
const heavyAdvance = g => { const [o, i] = mapIndex(g); return advance(g) + hvStore(o, i, heavy); };

// The cap height at the heavy instance: OS/2 plus MVAR's cpht delta.
let cap = i16(need('OS/2'), 88);
const mv = T.MVAR?.b;
if (mv) {
  const size = u16(mv, 6), count = u16(mv, 8), so = u16(mv, 10);
  for (let r = 0; r < count; r++) {
    const o = 12 + r * size;
    if (mv.toString('latin1', o, o + 4) === 'cpht') cap += store(mv, so)(u16(mv, o + 4), u16(mv, o + 6), heavy);
  }
}

// cmap: code point -> glyph id (format 12, else 3/1 format 4).
const cmap = need('cmap');
let f12 = null, f4 = null;
for (let i = 0; i < u16(cmap, 2); i++) {
  const p = u16(cmap, 4 + i * 8), e = u16(cmap, 6 + i * 8), o = u32(cmap, 8 + i * 8), f = u16(cmap, o);
  if (f === 12) f12 = o; else if (f === 4 && p === 3 && e === 1) f4 = o;
}
const glyph = c => {
  if (f12 !== null) {
    for (let g = 0; g < u32(cmap, f12 + 12); g++) {
      const s = u32(cmap, f12 + 16 + g * 12), e = u32(cmap, f12 + 20 + g * 12);
      if (c >= s && c <= e) return u32(cmap, f12 + 24 + g * 12) + (c - s);
    }
    return 0;
  }
  const o = f4, segX2 = u16(cmap, o + 6), ends = o + 14, starts = ends + segX2 + 2;
  const deltas = starts + segX2, ranges = deltas + segX2;
  for (let s = 0; s < segX2 / 2; s++) {
    const end = u16(cmap, ends + 2 * s), start = u16(cmap, starts + 2 * s);
    if (c < start || c > end) continue;
    const delta = u16(cmap, deltas + 2 * s), ro = u16(cmap, ranges + 2 * s);
    let g = ro === 0 ? (c + delta) & 0xffff : u16(cmap, ranges + 2 * s + ro + 2 * (c - start));
    if (ro !== 0 && g) g = (g + delta) & 0xffff;
    return g;
  }
  return 0;
};

// The characters text-behind-subject draws: capitals and digits of Latin
// (with Vietnamese), Greek and Cyrillic, the space and a little punctuation.
const cps = new Set([0x20, ...[...".,'’-–&·!?:/()#"].map(c => c.codePointAt(0))]);
const capital = c => { const s = String.fromCodePoint(c); return s === s.toUpperCase() && s !== s.toLowerCase(); };
for (let c = 0x30; c <= 0x39; c++) cps.add(c);
for (const [lo, hi] of [[0x41, 0x5a], [0xc0, 0xde], [0x100, 0x17f], [0x1a0, 0x1b0], [0x386, 0x3ab], [0x400, 0x42f], [0x1ea0, 0x1ef9]])
  for (let c = lo; c <= hi; c++) if (capital(c)) cps.add(c);
const rows = [];
for (const c of [...cps].sort((a, b) => a - b)) {
  const g = glyph(c);
  if (!g || g >= numGlyphs) continue;
  rows.push([c, heavyAdvance(g), advance(g)]);
}
const hex = c => '0x' + c.toString(16).toUpperCase().padStart(4, '0');
const lines = [`UPM ${upm}`, `CAP ${cap}`];
let line = '   ';
for (const [c, h, r] of rows) {
  const item = ` (${hex(c)}, ${h}, ${r}),`;
  if (line.length + item.length > 96) { lines.push(line); line = '   '; }
  line += item;
}
lines.push(line);
console.log(lines.join('\n'));
