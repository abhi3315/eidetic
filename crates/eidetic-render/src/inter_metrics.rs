//! Advance widths of the bundled `fonts/InterVariable.woff2` for the
//! characters text-behind-subject draws, so its layout is computed here
//! rather than by the browser. Two instances, both at fvar endpoints or the
//! default (so `avar` cannot move them): heavy (`wght` 900, `opsz` 32: hmtx
//! plus the HVAR deltas) for the text and regular (the default instance,
//! `wght` 400, `opsz` 14: plain hmtx) for the kicker, in font units. The
//! test below rebuilds the table from the font itself with
//! `inter_metrics.mjs` (Node, which can unpack WOFF2's Brotli) and prints the
//! replacement when they disagree.

/// Font units per em.
pub(crate) const UPM: u16 = 2048;
/// The heavy instance's cap height (`OS/2.sCapHeight` plus MVAR `cpht`).
pub(crate) const CAP_HEIGHT: u16 = 1490;

/// `(code point, heavy advance, regular advance)`, sorted by code point.
#[rustfmt::skip]
pub(crate) const ADVANCES: &[(u32, u16, u16)] = &[
    (0x0020, 376, 576), (0x0021, 552, 589), (0x0023, 1324, 1297), (0x0026, 1392, 1319),
    (0x0027, 586, 614), (0x0028, 736, 747), (0x0029, 736, 747), (0x002C, 544, 590),
    (0x002D, 940, 942), (0x002E, 544, 590), (0x002F, 812, 738), (0x0030, 1396, 1292),
    (0x0031, 846, 833), (0x0032, 1291, 1249), (0x0033, 1306, 1265), (0x0034, 1414, 1323),
    (0x0035, 1270, 1215), (0x0036, 1322, 1270), (0x0037, 1186, 1159), (0x0038, 1314, 1267),
    (0x0039, 1322, 1270), (0x003A, 544, 590), (0x003F, 1238, 1047), (0x0041, 1565, 1413),
    (0x0042, 1331, 1340), (0x0043, 1494, 1496), (0x0044, 1456, 1478), (0x0045, 1294, 1231),
    (0x0046, 1239, 1209), (0x0047, 1516, 1528), (0x0048, 1488, 1522), (0x0049, 576, 550),
    (0x004A, 1199, 1169), (0x004B, 1493, 1376), (0x004C, 1178, 1158), (0x004D, 1894, 1850),
    (0x004E, 1512, 1543), (0x004F, 1528, 1566), (0x0050, 1327, 1308), (0x0051, 1528, 1566),
    (0x0052, 1363, 1318), (0x0053, 1403, 1314), (0x0054, 1344, 1322), (0x0055, 1444, 1524),
    (0x0056, 1536, 1413), (0x0057, 2124, 2018), (0x0058, 1518, 1397), (0x0059, 1496, 1390),
    (0x005A, 1336, 1288), (0x00B7, 544, 590), (0x00C0, 1565, 1413), (0x00C1, 1565, 1413),
    (0x00C2, 1565, 1413), (0x00C3, 1565, 1413), (0x00C4, 1565, 1413), (0x00C5, 1565, 1413),
    (0x00C6, 2167, 2035), (0x00C7, 1494, 1496), (0x00C8, 1294, 1231), (0x00C9, 1294, 1231),
    (0x00CA, 1294, 1231), (0x00CB, 1294, 1231), (0x00CC, 576, 550), (0x00CD, 576, 550),
    (0x00CE, 576, 550), (0x00CF, 576, 550), (0x00D0, 1579, 1505), (0x00D1, 1512, 1543),
    (0x00D2, 1528, 1566), (0x00D3, 1528, 1566), (0x00D4, 1528, 1566), (0x00D5, 1528, 1566),
    (0x00D6, 1528, 1566), (0x00D8, 1528, 1566), (0x00D9, 1444, 1524), (0x00DA, 1444, 1524),
    (0x00DB, 1444, 1524), (0x00DC, 1444, 1524), (0x00DD, 1496, 1390), (0x00DE, 1396, 1302),
    (0x0100, 1565, 1413), (0x0102, 1565, 1413), (0x0104, 1565, 1413), (0x0106, 1494, 1496),
    (0x0108, 1494, 1496), (0x010A, 1494, 1496), (0x010C, 1494, 1496), (0x010E, 1456, 1478),
    (0x0110, 1579, 1505), (0x0112, 1294, 1231), (0x0114, 1294, 1231), (0x0116, 1294, 1231),
    (0x0118, 1294, 1231), (0x011A, 1294, 1231), (0x011C, 1516, 1528), (0x011E, 1516, 1528),
    (0x0120, 1516, 1528), (0x0122, 1516, 1528), (0x0124, 1488, 1522), (0x0126, 1674, 1590),
    (0x0128, 576, 550), (0x012A, 576, 550), (0x012C, 576, 550), (0x012E, 576, 550),
    (0x0130, 576, 550), (0x0132, 1775, 1719), (0x0134, 1199, 1169), (0x0136, 1493, 1376),
    (0x0139, 1178, 1158), (0x013B, 1178, 1158), (0x013D, 1178, 1158), (0x013F, 1178, 1152),
    (0x0141, 1278, 1218), (0x0143, 1512, 1543), (0x0145, 1512, 1543), (0x0147, 1512, 1543),
    (0x014A, 1512, 1543), (0x014C, 1528, 1566), (0x014E, 1528, 1566), (0x0150, 1528, 1566),
    (0x0152, 2174, 2058), (0x0154, 1363, 1318), (0x0156, 1363, 1318), (0x0158, 1363, 1318),
    (0x015A, 1403, 1314), (0x015C, 1403, 1314), (0x015E, 1403, 1314), (0x0160, 1403, 1314),
    (0x0162, 1344, 1322), (0x0164, 1344, 1322), (0x0166, 1344, 1322), (0x0168, 1444, 1524),
    (0x016A, 1444, 1524), (0x016C, 1444, 1524), (0x016E, 1444, 1524), (0x0170, 1444, 1524),
    (0x0172, 1444, 1524), (0x0174, 2124, 2018), (0x0176, 1496, 1390), (0x0178, 1496, 1390),
    (0x0179, 1336, 1288), (0x017B, 1336, 1288), (0x017D, 1336, 1288), (0x01A0, 1528, 1560),
    (0x01A2, 1978, 1784), (0x01A4, 1807, 1588), (0x01A6, 1586, 1486), (0x01A7, 1403, 1314),
    (0x01A9, 1378, 1292), (0x01AC, 1564, 1327), (0x01AE, 1344, 1322), (0x01AF, 1444, 1518),
    (0x0386, 1565, 1413), (0x0388, 1694, 1512), (0x0389, 1888, 1803), (0x038A, 976, 831),
    (0x038C, 1814, 1765), (0x038E, 1976, 1799), (0x038F, 1853, 1783), (0x0391, 1565, 1413),
    (0x0392, 1331, 1340), (0x0393, 1168, 1185), (0x0394, 1536, 1395), (0x0395, 1294, 1231),
    (0x0396, 1336, 1288), (0x0397, 1488, 1522), (0x0398, 1528, 1566), (0x0399, 576, 550),
    (0x039A, 1493, 1376), (0x039B, 1565, 1413), (0x039C, 1894, 1850), (0x039D, 1512, 1543),
    (0x039E, 1412, 1344), (0x039F, 1528, 1566), (0x03A0, 1488, 1522), (0x03A1, 1327, 1308),
    (0x03A3, 1378, 1411), (0x03A4, 1344, 1322), (0x03A5, 1496, 1390), (0x03A6, 1808, 1803),
    (0x03A7, 1518, 1397), (0x03A8, 1832, 1802), (0x03A9, 1562, 1577), (0x03AA, 576, 550),
    (0x03AB, 1496, 1390), (0x0400, 1294, 1231), (0x0401, 1294, 1231), (0x0402, 1746, 1723),
    (0x0403, 1168, 1185), (0x0404, 1494, 1496), (0x0405, 1403, 1314), (0x0406, 576, 550),
    (0x0407, 576, 550), (0x0408, 1199, 1169), (0x0409, 2244, 2280), (0x040A, 2250, 2304),
    (0x040B, 1797, 1811), (0x040C, 1493, 1376), (0x040D, 1512, 1543), (0x040E, 1445, 1287),
    (0x040F, 1478, 1479), (0x0410, 1565, 1413), (0x0411, 1297, 1323), (0x0412, 1331, 1340),
    (0x0413, 1168, 1185), (0x0414, 1735, 1678), (0x0415, 1294, 1231), (0x0416, 2206, 1966),
    (0x0417, 1306, 1265), (0x0418, 1512, 1543), (0x0419, 1512, 1543), (0x041A, 1493, 1376),
    (0x041B, 1512, 1532), (0x041C, 1894, 1850), (0x041D, 1488, 1522), (0x041E, 1528, 1566),
    (0x041F, 1488, 1522), (0x0420, 1327, 1308), (0x0421, 1494, 1496), (0x0422, 1344, 1322),
    (0x0423, 1445, 1287), (0x0424, 1704, 1696), (0x0425, 1518, 1397), (0x0426, 1648, 1476),
    (0x0427, 1429, 1434), (0x0428, 2048, 1961), (0x0429, 2128, 1991), (0x042A, 1680, 1672),
    (0x042B, 1888, 1808), (0x042C, 1336, 1330), (0x042D, 1494, 1496), (0x042E, 2124, 2078),
    (0x042F, 1363, 1318), (0x1EA0, 1565, 1413), (0x1EA2, 1565, 1413), (0x1EA4, 1565, 1413),
    (0x1EA6, 1565, 1413), (0x1EA8, 1565, 1413), (0x1EAA, 1565, 1413), (0x1EAC, 1565, 1413),
    (0x1EAE, 1565, 1413), (0x1EB0, 1565, 1413), (0x1EB2, 1565, 1413), (0x1EB4, 1565, 1413),
    (0x1EB6, 1565, 1413), (0x1EB8, 1294, 1231), (0x1EBA, 1294, 1231), (0x1EBC, 1294, 1231),
    (0x1EBE, 1294, 1231), (0x1EC0, 1294, 1231), (0x1EC2, 1294, 1231), (0x1EC4, 1294, 1231),
    (0x1EC6, 1294, 1231), (0x1EC8, 576, 550), (0x1ECA, 576, 550), (0x1ECC, 1528, 1566),
    (0x1ECE, 1528, 1566), (0x1ED0, 1528, 1566), (0x1ED2, 1528, 1566), (0x1ED4, 1528, 1566),
    (0x1ED6, 1528, 1566), (0x1ED8, 1528, 1566), (0x1EDA, 1528, 1560), (0x1EDC, 1528, 1560),
    (0x1EDE, 1528, 1560), (0x1EE0, 1528, 1560), (0x1EE2, 1528, 1560), (0x1EE4, 1444, 1524),
    (0x1EE6, 1444, 1524), (0x1EE8, 1444, 1518), (0x1EEA, 1444, 1518), (0x1EEC, 1444, 1518),
    (0x1EEE, 1444, 1518), (0x1EF0, 1444, 1518), (0x1EF2, 1496, 1390), (0x1EF4, 1496, 1390),
    (0x1EF6, 1496, 1390), (0x1EF8, 1496, 1390), (0x2013, 1024, 1024), (0x2019, 527, 534),
];

/// `c`'s advances in em as `(heavy, regular)`, or None when the table does
/// not hold it.
pub(crate) fn advances(c: char) -> Option<(f64, f64)> {
    let i = ADVANCES
        .binary_search_by_key(&(c as u32), |&(cp, ..)| cp)
        .ok()?;
    let (_, heavy, regular) = ADVANCES[i];
    let upm = f64::from(UPM);
    Some((f64::from(heavy) / upm, f64::from(regular) / upm))
}

/// The heavy instance's cap height in em.
pub(crate) fn cap_height() -> f64 {
    f64::from(CAP_HEIGHT) / f64::from(UPM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Reads a WOFF2 font's head, hhea, maxp, hmtx (null or transformed),
    /// fvar, HVAR, OS/2, MVAR and cmap, and prints UPM, the heavy cap height
    /// and the advance table as Rust tuples.
    const METRICS: &str = include_str!("inter_metrics.mjs");

    #[test]
    fn the_table_is_the_bundled_fonts_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let js = dir.path().join("metrics.mjs");
        std::fs::write(&js, METRICS).unwrap();
        let font =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fonts/InterVariable.woff2");
        let mut cmd = std::process::Command::new("node");
        cmd.arg(&js).arg(&font);
        let out = match eidetic_ingest::subprocess::run(&mut cmd, &js, Duration::from_secs(30)) {
            Ok(out) => out,
            Err(eidetic_ingest::Error::SubprocessFailed { stderr_tail, .. }) => {
                panic!("the metrics scan failed under Node: {stderr_tail}")
            }
            Err(e) => {
                eprintln!("skipping: node did not run: {e}");
                return;
            }
        };
        let text = String::from_utf8(out.stdout).unwrap();
        let mut lines = text.lines();
        let mut number = |key: &str| -> u16 {
            lines
                .next()
                .and_then(|line| line.strip_prefix(key))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or_else(|| panic!("no {key} in {text}"))
        };
        let (upm, cap) = (number("UPM"), number("CAP"));
        let rest = text.lines().skip(2).collect::<Vec<_>>().join("\n");
        let scanned: Vec<(u32, u16, u16)> = rest
            .split("),")
            .filter_map(|item| {
                let mut it = item.trim().trim_start_matches('(').split(", ");
                let cp = u32::from_str_radix(it.next()?.trim_start_matches("0x"), 16).ok()?;
                Some((cp, it.next()?.parse().ok()?, it.next()?.parse().ok()?))
            })
            .collect();
        assert!(scanned.len() > 100, "{text}");
        assert!(
            (upm, cap) == (UPM, CAP_HEIGHT) && scanned == ADVANCES,
            "the metrics are not the font's; replace UPM with {upm}, CAP_HEIGHT with {cap} \
             and ADVANCES with:\n{rest}"
        );
    }

    #[test]
    fn every_capital_and_digit_has_advances() {
        for c in "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 ÀÉÖŁŚŽĐƠƯẠỆỸΑΩΆЖЯЁ.,'’-–&·!?:/()#".chars()
        {
            let (heavy, regular) = advances(c).unwrap_or_else(|| panic!("{c:?}"));
            assert!(heavy > 0.1 && heavy < 1.5, "{c:?}: {heavy}");
            assert!(regular > 0.1 && regular < 1.5, "{c:?}: {regular}");
        }
        // Heavy diagonals are wider than regular ones.
        let (h, r) = advances('W').unwrap();
        assert!(h > r, "{h} {r}");
        for c in ['a', 'ß', '中', '😀'] {
            assert!(advances(c).is_none(), "{c:?}");
        }
        let cap = cap_height();
        assert!(cap > 0.65 && cap < 0.8, "{cap}");
    }
}
