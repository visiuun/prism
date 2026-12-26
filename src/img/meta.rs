//! EXIF / XMP helpers. Metadata is carried as raw bytes and patched in place,
//! because a decode/re-encode round trip would move data and break MakerNote offsets.

#[derive(Clone, Default, Debug)]
pub struct Meta {
    /// Raw TIFF structure (no "Exif\0\0" prefix).
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
}

impl Meta {
    pub fn any(&self) -> bool {
        self.exif.is_some() || self.xmp.is_some() || self.icc.is_some()
    }
}

/// Strip an "Exif\0\0" prefix and reject anything that is not a TIFF structure.
pub fn normalize_exif(raw: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let raw = raw?;
    let tiff = if raw.starts_with(b"Exif\0\0") { raw[6..].to_vec() } else { raw };
    if tiff.len() >= 8 && (tiff.starts_with(b"II*\0") || tiff.starts_with(b"MM\0*")) {
        Some(tiff)
    } else {
        None
    }
}

fn rd16(d: &[u8], off: usize, le: bool) -> Option<u16> {
    let b = d.get(off..off + 2)?;
    Some(if le {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    })
}

fn rd32(d: &[u8], off: usize, le: bool) -> Option<u32> {
    let b = d.get(off..off + 4)?;
    Some(if le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    })
}

/// Location of the IFD0 Orientation value, if present.
fn orientation_slot(tiff: &[u8]) -> Option<(usize, bool)> {
    let le = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let ifd = rd32(tiff, 4, le)? as usize;
    let count = rd16(tiff, ifd, le)? as usize;
    for i in 0..count {
        let off = ifd + 2 + i * 12;
        let tag = rd16(tiff, off, le)?;
        let typ = rd16(tiff, off + 2, le)?;
        let cnt = rd32(tiff, off + 4, le)?;
        if tag == 0x0112 && typ == 3 && cnt == 1 {
            return Some((off + 8, le));
        }
    }
    None
}

pub fn exif_orientation(tiff: Option<&[u8]>) -> u8 {
    let Some(t) = tiff else { return 1 };
    match orientation_slot(t).and_then(|(off, le)| rd16(t, off, le)) {
        Some(v @ 1..=8) => v as u8,
        _ => 1,
    }
}

/// Set EXIF Orientation to 1 in place, leaving every other byte untouched.
pub fn exif_reset_orientation(tiff: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let mut t = tiff?;
    if let Some((off, le)) = orientation_slot(&t) {
        let v = if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() };
        t[off..off + 2].copy_from_slice(&v);
    }
    Some(t)
}

/// Rewrite tiff:Orientation to 1 in XMP (attribute and element forms).
pub fn xmp_reset_orientation(xmp: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let x = xmp?;
    let Ok(s) = String::from_utf8(x.clone()) else { return Some(x) };
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find("tiff:Orientation") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + "tiff:Orientation".len()..];
        // attribute form: tiff:Orientation = "6"
        let trimmed = tail.trim_start();
        let ws = tail.len() - trimmed.len();
        if let Some(after_eq) = trimmed.strip_prefix('=') {
            let a2 = after_eq.trim_start();
            let ws2 = after_eq.len() - a2.len();
            let q = a2.chars().next();
            if matches!(q, Some('"') | Some('\'')) && a2[1..].chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                let q = q.unwrap();
                if a2[2..].starts_with(q) {
                    out.push_str("tiff:Orientation");
                    out.push_str(&tail[..ws]);
                    out.push('=');
                    out.push_str(&after_eq[..ws2]);
                    out.push(q);
                    out.push('1');
                    out.push(q);
                    rest = &a2[3..];
                    continue;
                }
            }
        }
        // element form: <tiff:Orientation>6</tiff:Orientation>
        if let Some(body) = tail.strip_prefix('>') {
            let b2 = body.trim_start();
            if let Some(d) = b2.chars().next().filter(|c| c.is_ascii_digit()) {
                let after = b2[d.len_utf8()..].trim_start();
                if after.starts_with("</tiff:Orientation>") {
                    out.push_str("tiff:Orientation>1");
                    rest = after;
                    continue;
                }
            }
        }
        out.push_str("tiff:Orientation");
        rest = tail;
    }
    out.push_str(rest);
    Some(out.into_bytes())
}
