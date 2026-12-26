//! Minimal ISOBMFF / HEIF reader for AVIF and HEIC stills.
//!
//! Finds the primary item (plain or tiled grid), its alpha plane, rotation and
//! mirroring, the colour profile, and the EXIF / XMP items.

use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub id: u32,
    pub kind: [u8; 4],
    pub content_type: String,
    pub extents: Vec<(u64, u64)>,
    pub construction_method: u8,
    pub props: Vec<usize>,
}

#[derive(Clone, Debug)]
pub enum Prop {
    Irot(u8),
    Imir(u8),
    ColrIcc(Vec<u8>),
    ColrNclx { matrix: u16, full_range: bool },
    AuxC(String),
    Other,
}

#[derive(Default, Debug)]
pub struct Heif {
    pub primary: u32,
    pub items: HashMap<u32, Item>,
    pub props: Vec<Prop>,
    /// (type, from, to-list)
    pub refs: Vec<([u8; 4], u32, Vec<u32>)>,
    pub idat: Vec<u8>,
    pub major_brand: [u8; 4],
    pub compatible: Vec<[u8; 4]>,
}

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self { d, p: 0 }
    }
    fn left(&self) -> usize {
        self.d.len().saturating_sub(self.p)
    }
    fn u8(&mut self) -> Option<u8> {
        let v = *self.d.get(self.p)?;
        self.p += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        let b = self.d.get(self.p..self.p + 2)?;
        self.p += 2;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        let b = self.d.get(self.p..self.p + 4)?;
        self.p += 4;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Option<u64> {
        let b = self.d.get(self.p..self.p + 8)?;
        self.p += 8;
        Some(u64::from_be_bytes(b.try_into().ok()?))
    }
    fn sized(&mut self, n: u8) -> Option<u64> {
        match n {
            0 => Some(0),
            4 => self.u32().map(u64::from),
            8 => self.u64(),
            2 => self.u16().map(u64::from),
            1 => self.u8().map(u64::from),
            _ => None,
        }
    }
    fn fourcc(&mut self) -> Option<[u8; 4]> {
        let b = self.d.get(self.p..self.p + 4)?;
        self.p += 4;
        Some([b[0], b[1], b[2], b[3]])
    }
    fn cstr(&mut self) -> String {
        let start = self.p;
        while self.p < self.d.len() && self.d[self.p] != 0 {
            self.p += 1;
        }
        let s = String::from_utf8_lossy(&self.d[start..self.p]).into_owned();
        self.p = (self.p + 1).min(self.d.len());
        s
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let b = self.d.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(b)
    }
    /// Next box: (type, body).
    fn next_box(&mut self) -> Option<([u8; 4], &'a [u8])> {
        if self.left() < 8 {
            return None;
        }
        let start = self.p;
        let mut size = self.u32()? as u64;
        let kind = self.fourcc()?;
        if size == 1 {
            size = self.u64()?;
        } else if size == 0 {
            size = (self.d.len() - start) as u64;
        }
        let header = self.p - start;
        let end = start.checked_add(size as usize)?;
        if end > self.d.len() || (size as usize) < header {
            return None;
        }
        let body = &self.d[self.p..end];
        self.p = end;
        Some((kind, body))
    }
}

/// Iterate the top-level boxes of a file (also used for JPEG XL containers).
pub fn top_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut r = Reader::new(data);
    let mut out = Vec::new();
    while let Some(b) = r.next_box() {
        out.push(b);
    }
    out
}

pub fn parse(data: &[u8]) -> Option<Heif> {
    let mut h = Heif::default();
    let mut meta = None;
    for (kind, body) in top_boxes(data) {
        match &kind {
            b"ftyp" => {
                let mut r = Reader::new(body);
                h.major_brand = r.fourcc()?;
                r.u32()?;
                while r.left() >= 4 {
                    h.compatible.push(r.fourcc()?);
                }
            }
            b"meta" => meta = Some(body),
            _ => {}
        }
    }
    let meta = meta?;
    let mut r = Reader::new(meta);
    r.u32()?; // version + flags
    while let Some((kind, body)) = r.next_box() {
        match &kind {
            b"pitm" => {
                let mut b = Reader::new(body);
                let v = b.u8()?;
                b.bytes(3)?;
                h.primary = if v == 0 { b.u16()? as u32 } else { b.u32()? };
            }
            b"iinf" => parse_iinf(body, &mut h)?,
            b"iloc" => parse_iloc(body, &mut h)?,
            b"iprp" => parse_iprp(body, &mut h)?,
            b"iref" => parse_iref(body, &mut h)?,
            b"idat" => h.idat = body.to_vec(),
            _ => {}
        }
    }
    Some(h)
}

fn parse_iinf(body: &[u8], h: &mut Heif) -> Option<()> {
    let mut r = Reader::new(body);
    let v = r.u8()?;
    r.bytes(3)?;
    let _count = if v == 0 { r.u16()? as u32 } else { r.u32()? };
    while let Some((kind, ib)) = r.next_box() {
        if &kind != b"infe" {
            continue;
        }
        let mut b = Reader::new(ib);
        let v = b.u8()?;
        b.bytes(3)?;
        if v < 2 {
            continue;
        }
        let id = if v == 2 { b.u16()? as u32 } else { b.u32()? };
        b.u16()?; // protection index
        let item_type = b.fourcc()?;
        let _name = b.cstr();
        let content_type = if &item_type == b"mime" { b.cstr() } else { String::new() };
        let it = h.items.entry(id).or_default();
        it.id = id;
        it.kind = item_type;
        it.content_type = content_type;
    }
    Some(())
}

fn parse_iloc(body: &[u8], h: &mut Heif) -> Option<()> {
    let mut r = Reader::new(body);
    let v = r.u8()?;
    r.bytes(3)?;
    let a = r.u8()?;
    let b = r.u8()?;
    let (off_size, len_size, base_size) = (a >> 4, a & 15, b >> 4);
    let idx_size = if v == 1 || v == 2 { b & 15 } else { 0 };
    let count = if v < 2 { r.u16()? as u32 } else { r.u32()? };
    for _ in 0..count {
        let id = if v < 2 { r.u16()? as u32 } else { r.u32()? };
        let method = if v == 1 || v == 2 { (r.u16()? & 15) as u8 } else { 0 };
        r.u16()?; // data reference index
        let base = r.sized(base_size)?;
        let n = r.u16()?;
        let mut extents = Vec::new();
        for _ in 0..n {
            if idx_size > 0 {
                r.sized(idx_size)?;
            }
            let off = r.sized(off_size)?;
            let len = r.sized(len_size)?;
            extents.push((base + off, len));
        }
        let it = h.items.entry(id).or_default();
        it.id = id;
        it.extents = extents;
        it.construction_method = method;
    }
    Some(())
}

fn parse_iprp(body: &[u8], h: &mut Heif) -> Option<()> {
    let mut r = Reader::new(body);
    while let Some((kind, b)) = r.next_box() {
        match &kind {
            b"ipco" => {
                let mut pr = Reader::new(b);
                while let Some((pk, pb)) = pr.next_box() {
                    h.props.push(parse_prop(&pk, pb));
                }
            }
            b"ipma" => {
                let mut m = Reader::new(b);
                let v = m.u8()?;
                let flags = m.bytes(3)?[2];
                let count = m.u32()?;
                for _ in 0..count {
                    let id = if v < 1 { m.u16()? as u32 } else { m.u32()? };
                    let n = m.u8()?;
                    let mut list = Vec::new();
                    for _ in 0..n {
                        let idx = if flags & 1 == 1 {
                            (m.u16()? & 0x7fff) as usize
                        } else {
                            (m.u8()? & 0x7f) as usize
                        };
                        if idx > 0 {
                            list.push(idx - 1);
                        }
                    }
                    let it = h.items.entry(id).or_default();
                    it.id = id;
                    it.props.extend(list);
                }
            }
            _ => {}
        }
    }
    Some(())
}

fn parse_prop(kind: &[u8; 4], b: &[u8]) -> Prop {
    let mut r = Reader::new(b);
    match kind {
        b"irot" => Prop::Irot(b.first().copied().unwrap_or(0) & 3),
        b"imir" => Prop::Imir(b.first().copied().unwrap_or(0) & 1),
        b"colr" => match r.fourcc() {
            Some(t) if &t == b"prof" || &t == b"rICC" => Prop::ColrIcc(b[4..].to_vec()),
            Some(t) if &t == b"nclx" => {
                let _pri = r.u16();
                let _trc = r.u16();
                let matrix = r.u16().unwrap_or(2);
                let full = r.u8().map(|f| f & 0x80 != 0).unwrap_or(true);
                Prop::ColrNclx { matrix, full_range: full }
            }
            _ => Prop::Other,
        },
        b"auxC" => {
            r.u32();
            Prop::AuxC(r.cstr())
        }
        _ => Prop::Other,
    }
}

fn parse_iref(body: &[u8], h: &mut Heif) -> Option<()> {
    let mut r = Reader::new(body);
    let v = r.u8()?;
    r.bytes(3)?;
    while let Some((kind, b)) = r.next_box() {
        let mut m = Reader::new(b);
        let from = if v == 0 { m.u16()? as u32 } else { m.u32()? };
        let n = m.u16()?;
        let mut to = Vec::new();
        for _ in 0..n {
            to.push(if v == 0 { m.u16()? as u32 } else { m.u32()? });
        }
        h.refs.push((kind, from, to));
    }
    Some(())
}

impl Heif {
    pub fn item_data(&self, file: &[u8], id: u32) -> Option<Vec<u8>> {
        let it = self.items.get(&id)?;
        let src: &[u8] = if it.construction_method == 1 { &self.idat } else { file };
        let mut out = Vec::new();
        if it.extents.is_empty() {
            return None;
        }
        for &(off, len) in &it.extents {
            let off = off as usize;
            let end = if len == 0 { src.len() } else { off.checked_add(len as usize)? };
            out.extend_from_slice(src.get(off..end)?);
        }
        Some(out)
    }

    pub fn props_of(&self, id: u32) -> Vec<&Prop> {
        self.items
            .get(&id)
            .map(|it| it.props.iter().filter_map(|&i| self.props.get(i)).collect())
            .unwrap_or_default()
    }

    /// Items that reference `to` with the given reference type (e.g. alpha planes, EXIF).
    pub fn referencing(&self, kind: &[u8; 4], to: u32) -> Vec<u32> {
        self.refs
            .iter()
            .filter(|(k, _, t)| k == kind && t.contains(&to))
            .map(|(_, f, _)| *f)
            .collect()
    }

    /// Items referenced by `from` (e.g. the tiles of a grid).
    pub fn referenced_by(&self, kind: &[u8; 4], from: u32) -> Vec<u32> {
        self.refs
            .iter()
            .filter(|(k, f, _)| k == kind && *f == from)
            .flat_map(|(_, _, t)| t.clone())
            .collect()
    }

    pub fn alpha_item(&self) -> Option<u32> {
        self.referencing(b"auxl", self.primary).into_iter().find(|&id| {
            self.props_of(id).iter().any(
                |p| matches!(p, Prop::AuxC(s) if s == "urn:mpeg:mpegB:cicp:systems:auxiliary:alpha" || s == "urn:mpeg:hevc:2015:auxid:1"),
            )
        })
    }

    /// (rotation in 90° anticlockwise steps, mirror axis) of the primary item.
    pub fn transform(&self) -> (u8, Option<u8>) {
        let mut rot = 0;
        let mut mir = None;
        for p in self.props_of(self.primary) {
            match p {
                Prop::Irot(r) => rot = *r,
                Prop::Imir(m) => mir = Some(*m),
                _ => {}
            }
        }
        (rot, mir)
    }

    pub fn icc(&self) -> Option<Vec<u8>> {
        self.props_of(self.primary).into_iter().find_map(|p| match p {
            Prop::ColrIcc(d) if !d.is_empty() => Some(d.clone()),
            _ => None,
        })
    }

    pub fn nclx(&self, id: u32) -> Option<(u16, bool)> {
        self.props_of(id).into_iter().find_map(|p| match p {
            Prop::ColrNclx { matrix, full_range } => Some((*matrix, *full_range)),
            _ => None,
        })
    }

    /// Raw TIFF EXIF (the 4-byte header offset of the HEIF Exif item is stripped).
    pub fn exif(&self, file: &[u8]) -> Option<Vec<u8>> {
        let id = self
            .referencing(b"cdsc", self.primary)
            .into_iter()
            .find(|id| self.items.get(id).map(|i| &i.kind == b"Exif").unwrap_or(false))
            .or_else(|| self.items.values().find(|i| &i.kind == b"Exif").map(|i| i.id))?;
        let data = self.item_data(file, id)?;
        if data.len() < 4 {
            return None;
        }
        let off = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let tiff = data.get(4 + off..)?;
        let tiff = if tiff.starts_with(b"Exif\0\0") { &tiff[6..] } else { tiff };
        Some(tiff.to_vec())
    }

    pub fn xmp(&self, file: &[u8]) -> Option<Vec<u8>> {
        let id = self
            .items
            .values()
            .find(|i| &i.kind == b"mime" && i.content_type.contains("rdf+xml"))
            .map(|i| i.id)?;
        self.item_data(file, id)
    }

    pub fn is_grid(&self, id: u32) -> bool {
        self.items.get(&id).map(|i| &i.kind == b"grid").unwrap_or(false)
    }

    pub fn kind(&self, id: u32) -> Option<[u8; 4]> {
        self.items.get(&id).map(|i| i.kind)
    }
}

/// Grid descriptor: (rows, cols, output width, output height).
pub fn parse_grid(data: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let mut r = Reader::new(data);
    r.u8()?;
    let flags = r.u8()?;
    let rows = r.u8()? as u32 + 1;
    let cols = r.u8()? as u32 + 1;
    let (w, h) = if flags & 1 == 1 {
        (r.u32()?, r.u32()?)
    } else {
        (r.u16()? as u32, r.u16()? as u32)
    };
    Some((rows, cols, w, h))
}
