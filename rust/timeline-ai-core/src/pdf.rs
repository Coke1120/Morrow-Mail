use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::Value;

use crate::export::plain_lines;

const MAX_FONT_BYTES: usize = 80 * 1024 * 1024;
const PAGE_WIDTH: f32 = 595.0;
const PAGE_HEIGHT: f32 = 842.0;
const MARGIN: f32 = 48.0;
const CONTENT_WIDTH: f32 = PAGE_WIDTH - 2.0 * MARGIN;
const HEADER_Y: f32 = PAGE_HEIGHT - MARGIN - 10.0;
const BODY_START_Y: f32 = HEADER_Y - 24.0;
const BODY_MIN_Y: f32 = MARGIN + 22.0;
const FOOTER_Y: f32 = MARGIN - 12.0;
const HEADER_FONT_SIZE: f32 = 11.0;
const BODY_FONT_SIZE: f32 = 10.0;
const BODY_LINE_HEIGHT: f32 = 14.0;
const FOOTER_FONT_SIZE: f32 = 9.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FontSlot {
    Primary,
    Fallback,
}

impl FontSlot {
    fn resource_name(self) -> &'static str {
        match self {
            Self::Primary => "/F1",
            Self::Fallback => "/F2",
        }
    }
}

#[derive(Clone)]
struct Format4Segment {
    start_code: u16,
    end_code: u16,
    id_delta: i16,
    id_range_offset: u16,
    id_range_offset_pos: usize,
}

#[derive(Clone)]
struct Format12Group {
    start_char: u32,
    end_char: u32,
    start_gid: u32,
}

struct SfntFace<'a> {
    data: &'a [u8],
    tables: HashMap<[u8; 4], (usize, usize)>,
    units_per_em: u16,
    bbox: [i16; 4],
    ascender: i16,
    descender: i16,
    num_glyphs: u16,
    num_h_metrics: u16,
    hmtx_off: usize,
    hmtx_len: usize,
    glyf_off: usize,
    glyf_len: usize,
    loca_offsets: Vec<u32>,
    format12: Vec<Format12Group>,
    format4: Vec<Format4Segment>,
}

fn read_u16(data: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn read_i16(data: &[u8], off: usize) -> Option<i16> {
    let bytes: [u8; 2] = data.get(off..off.checked_add(2)?)?.try_into().ok()?;
    Some(i16::from_be_bytes(bytes))
}

fn read_u32(data: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

impl<'a> SfntFace<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() < 12 {
            return None;
        }
        if &data[0..4] == b"ttcf" {
            let num_fonts = read_u32(data, 8)?;
            let count = usize::try_from(num_fonts.min(32)).ok()?;
            for idx in 0..count {
                let off_pos = 12usize.checked_add(idx.checked_mul(4)?)?;
                let face_off = usize::try_from(read_u32(data, off_pos)?).ok()?;
                if let Some(face) = Self::parse_at(data, face_off) {
                    return Some(face);
                }
            }
            None
        } else {
            Self::parse_at(data, 0)
        }
    }

    fn parse_at(data: &'a [u8], face_off: usize) -> Option<Self> {
        let sfnt_tag = data.get(face_off..face_off.checked_add(4)?)?;
        if sfnt_tag != [0x00, 0x01, 0x00, 0x00] && sfnt_tag != b"true" {
            return None;
        }
        let num_tables = usize::from(read_u16(data, face_off.checked_add(4)?)?);
        if num_tables == 0 || num_tables > 256 {
            return None;
        }
        let dir_start = face_off.checked_add(12)?;
        let mut tables = HashMap::with_capacity(num_tables);
        for i in 0..num_tables {
            let rec_off = dir_start.checked_add(i.checked_mul(16)?)?;
            let tag: [u8; 4] = data.get(rec_off..rec_off + 4)?.try_into().ok()?;
            let tbl_off = usize::try_from(read_u32(data, rec_off + 8)?).ok()?;
            let tbl_len = usize::try_from(read_u32(data, rec_off + 12)?).ok()?;
            let tbl_end = tbl_off.checked_add(tbl_len)?;
            if tbl_end > data.len() {
                return None;
            }
            tables.insert(tag, (tbl_off, tbl_len));
        }

        let &(head_off, head_len) = tables.get(b"head")?;
        if head_len < 54 {
            return None;
        }
        let units_per_em = read_u16(data, head_off + 18)?;
        if !(16..=16384).contains(&units_per_em) {
            return None;
        }
        let bbox = [
            read_i16(data, head_off + 36)?,
            read_i16(data, head_off + 38)?,
            read_i16(data, head_off + 40)?,
            read_i16(data, head_off + 42)?,
        ];
        let index_to_loc_format = read_i16(data, head_off + 50)?;
        if index_to_loc_format != 0 && index_to_loc_format != 1 {
            return None;
        }

        let &(hhea_off, hhea_len) = tables.get(b"hhea")?;
        if hhea_len < 36 {
            return None;
        }
        let ascender = read_i16(data, hhea_off + 4)?;
        let descender = read_i16(data, hhea_off + 6)?;
        let num_h_metrics = read_u16(data, hhea_off + 34)?;
        if num_h_metrics == 0 {
            return None;
        }

        let &(maxp_off, maxp_len) = tables.get(b"maxp")?;
        if maxp_len < 6 {
            return None;
        }
        let num_glyphs = read_u16(data, maxp_off + 4)?;
        if num_glyphs == 0 || num_h_metrics > num_glyphs {
            return None;
        }

        let &(hmtx_off, hmtx_len) = tables.get(b"hmtx")?;
        let min_hmtx = usize::from(num_h_metrics) * 4
            + (usize::from(num_glyphs) - usize::from(num_h_metrics)) * 2;
        if hmtx_len < min_hmtx {
            return None;
        }

        let &(glyf_off, glyf_len) = tables.get(b"glyf")?;
        let &(loca_off, loca_len) = tables.get(b"loca")?;
        let entry_count = usize::from(num_glyphs) + 1;
        let mut loca_offsets = Vec::with_capacity(entry_count);
        if index_to_loc_format == 0 {
            if loca_len < entry_count * 2 {
                return None;
            }
            for i in 0..entry_count {
                let raw = read_u16(data, loca_off + i * 2)?;
                loca_offsets.push(u32::from(raw) * 2);
            }
        } else {
            if loca_len < entry_count * 4 {
                return None;
            }
            for i in 0..entry_count {
                loca_offsets.push(read_u32(data, loca_off + i * 4)?);
            }
        }
        for pair in loca_offsets.windows(2) {
            if pair[0] > pair[1] || usize::try_from(pair[1]).ok()? > glyf_len {
                return None;
            }
        }

        let &(cmap_off, cmap_len) = tables.get(b"cmap")?;
        let (format12, format4) = Self::parse_cmap(data, cmap_off, cmap_len)?;
        if format12.is_empty() && format4.is_empty() {
            return None;
        }

        Some(Self {
            data,
            tables,
            units_per_em,
            bbox,
            ascender,
            descender,
            num_glyphs,
            num_h_metrics,
            hmtx_off,
            hmtx_len,
            glyf_off,
            glyf_len,
            loca_offsets,
            format12,
            format4,
        })
    }

    fn parse_cmap(
        data: &[u8],
        cmap_off: usize,
        cmap_len: usize,
    ) -> Option<(Vec<Format12Group>, Vec<Format4Segment>)> {
        if cmap_len < 4 {
            return None;
        }
        let num_subtables = usize::from(read_u16(data, cmap_off + 2)?);
        let cmap_end = cmap_off.checked_add(cmap_len)?;
        if 4 + num_subtables.checked_mul(8)? > cmap_len {
            return None;
        }

        let mut best_12: Option<(u8, usize)> = None;
        let mut best_4: Option<(u8, usize)> = None;
        for i in 0..num_subtables {
            let rec_off = cmap_off + 4 + i * 8;
            let pid = read_u16(data, rec_off)?;
            let eid = read_u16(data, rec_off + 2)?;
            let sub_rel = usize::try_from(read_u32(data, rec_off + 4)?).ok()?;
            let sub_off = cmap_off.checked_add(sub_rel)?;
            if sub_off.checked_add(2)? > cmap_end {
                continue;
            }
            let fmt = read_u16(data, sub_off)?;
            let prio = match (pid, eid) {
                (3, 10) | (0, 4) => 4,
                (3, 1) | (0, 3) => 3,
                (0, 1) | (0, 0) => 2,
                _ => 0,
            };
            if prio == 0 {
                continue;
            }
            if fmt == 12 && best_12.is_none_or(|(p, _)| prio > p) {
                best_12 = Some((prio, sub_off));
            } else if fmt == 4 && best_4.is_none_or(|(p, _)| prio > p) {
                best_4 = Some((prio, sub_off));
            }
        }

        let f12 = match best_12 {
            Some((_, off)) => Self::parse_cmap_format12(data, off, cmap_end).unwrap_or_default(),
            None => Vec::new(),
        };
        let f4 = match best_4 {
            Some((_, off)) => Self::parse_cmap_format4(data, off, cmap_end).unwrap_or_default(),
            None => Vec::new(),
        };
        Some((f12, f4))
    }

    fn parse_cmap_format12(
        data: &[u8],
        off: usize,
        cmap_end: usize,
    ) -> Option<Vec<Format12Group>> {
        if off.checked_add(16)? > cmap_end {
            return None;
        }
        let num_groups = usize::try_from(read_u32(data, off + 12)?).ok()?;
        let groups_end = off.checked_add(16)?.checked_add(num_groups.checked_mul(12)?)?;
        if groups_end > cmap_end {
            return None;
        }
        let mut groups = Vec::with_capacity(num_groups);
        for i in 0..num_groups {
            let g_off = off + 16 + i * 12;
            let start_char = read_u32(data, g_off)?;
            let end_char = read_u32(data, g_off + 4)?;
            let start_gid = read_u32(data, g_off + 8)?;
            if start_char <= end_char {
                groups.push(Format12Group {
                    start_char,
                    end_char,
                    start_gid,
                });
            }
        }
        Some(groups)
    }

    fn parse_cmap_format4(
        data: &[u8],
        off: usize,
        cmap_end: usize,
    ) -> Option<Vec<Format4Segment>> {
        if off.checked_add(14)? > cmap_end {
            return None;
        }
        let length = usize::from(read_u16(data, off + 2)?);
        let sub_end = off.checked_add(length)?;
        if sub_end > cmap_end || length < 16 {
            return None;
        }
        let seg_count_x2 = usize::from(read_u16(data, off + 6)?);
        if seg_count_x2 == 0 || seg_count_x2 % 2 != 0 {
            return None;
        }
        let seg_count = seg_count_x2 / 2;
        let end_codes_off = off + 14;
        let start_codes_off = end_codes_off + seg_count * 2 + 2;
        let id_delta_off = start_codes_off + seg_count * 2;
        let id_range_off = id_delta_off + seg_count * 2;
        if id_range_off + seg_count * 2 > sub_end {
            return None;
        }
        let mut segments = Vec::with_capacity(seg_count);
        for i in 0..seg_count {
            let end_code = read_u16(data, end_codes_off + i * 2)?;
            let start_code = read_u16(data, start_codes_off + i * 2)?;
            let id_delta = read_i16(data, id_delta_off + i * 2)?;
            let id_range_offset_pos = id_range_off + i * 2;
            let id_range_offset = read_u16(data, id_range_offset_pos)?;
            if start_code <= end_code {
                segments.push(Format4Segment {
                    start_code,
                    end_code,
                    id_delta,
                    id_range_offset,
                    id_range_offset_pos,
                });
            }
        }
        Some(segments)
    }

    fn lookup_gid(&self, ch: char) -> u16 {
        let cp = ch as u32;
        if !self.format12.is_empty() {
            let idx = self.format12.partition_point(|g| g.end_char < cp);
            if let Some(g) = self.format12.get(idx) {
                if g.start_char <= cp && cp <= g.end_char {
                    let raw = g.start_gid.saturating_add(cp - g.start_char);
                    if let Ok(gid) = u16::try_from(raw) {
                        if gid < self.num_glyphs {
                            return gid;
                        }
                    }
                }
            }
        }
        if cp <= u32::from(u16::MAX) && !self.format4.is_empty() {
            let code = cp as u16;
            let idx = self.format4.partition_point(|s| s.end_code < code);
            if let Some(seg) = self.format4.get(idx) {
                if seg.start_code <= code && code <= seg.end_code {
                    let gid = if seg.id_range_offset == 0 {
                        (i32::from(code).wrapping_add(i32::from(seg.id_delta))) as u16
                    } else {
                        let delta_words = usize::from(code - seg.start_code);
                        let glyph_pos = seg
                            .id_range_offset_pos
                            .saturating_add(usize::from(seg.id_range_offset))
                            .saturating_add(delta_words * 2);
                        let raw = read_u16(self.data, glyph_pos).unwrap_or(0);
                        if raw == 0 {
                            0
                        } else {
                            (i32::from(raw).wrapping_add(i32::from(seg.id_delta))) as u16
                        }
                    };
                    if gid < self.num_glyphs {
                        return gid;
                    }
                }
            }
        }
        0
    }

    fn hmetric(&self, gid: u16) -> (u16, i16) {
        let idx = usize::from(gid);
        let nh = usize::from(self.num_h_metrics);
        if idx < nh {
            let off = self.hmtx_off + idx * 4;
            let adv = read_u16(self.data, off).unwrap_or(self.units_per_em / 2);
            let lsb = read_i16(self.data, off + 2).unwrap_or(0);
            (adv, lsb)
        } else {
            let last_adv = read_u16(self.data, self.hmtx_off + (nh - 1) * 4)
                .unwrap_or(self.units_per_em / 2);
            let lsb_off = self.hmtx_off + nh * 4 + (idx - nh) * 2;
            let lsb = if lsb_off + 2 <= self.hmtx_off + self.hmtx_len {
                read_i16(self.data, lsb_off).unwrap_or(0)
            } else {
                0
            };
            (last_adv, lsb)
        }
    }

    fn glyph_bytes(&self, gid: u16) -> &[u8] {
        let idx = usize::from(gid);
        let Some(&start) = self.loca_offsets.get(idx) else {
            return &[];
        };
        let Some(&end) = self.loca_offsets.get(idx + 1) else {
            return &[];
        };
        let s = self.glyf_off + start as usize;
        let e = self.glyf_off + end as usize;
        if s <= e && e <= self.glyf_off + self.glyf_len {
            &self.data[s..e]
        } else {
            &[]
        }
    }

    fn table_bytes(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        let &(off, len) = self.tables.get(tag)?;
        self.data.get(off..off + len)
    }

    fn scale_1000(&self, val: i32) -> i32 {
        let u = i32::from(self.units_per_em);
        if val >= 0 {
            (val * 1000 + u / 2) / u
        } else {
            (val * 1000 - u / 2) / u
        }
    }

    fn advance_pt(&self, gid: u16, font_size: f32) -> f32 {
        let (adv, _) = self.hmetric(gid);
        f32::from(adv) * font_size / f32::from(self.units_per_em)
    }
}

fn composite_component_positions(gbytes: &[u8]) -> Vec<(usize, u16)> {
    if gbytes.len() < 10 {
        return Vec::new();
    }
    let contours = i16::from_be_bytes([gbytes[0], gbytes[1]]);
    if contours >= 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = 10usize;
    while pos + 4 <= gbytes.len() {
        let flags = u16::from_be_bytes([gbytes[pos], gbytes[pos + 1]]);
        let comp_gid = u16::from_be_bytes([gbytes[pos + 2], gbytes[pos + 3]]);
        out.push((pos + 2, comp_gid));
        pos += 4;
        pos += if flags & 0x0001 != 0 { 4 } else { 2 };
        if flags & 0x0008 != 0 {
            pos += 2;
        } else if flags & 0x0040 != 0 {
            pos += 4;
        } else if flags & 0x0080 != 0 {
            pos += 8;
        }
        if flags & 0x0020 == 0 {
            break;
        }
    }
    out
}

struct FontSubset<'a> {
    face: &'a SfntFace<'a>,
    orig_gids: Vec<u16>,
    orig_to_new: HashMap<u16, u16>,
    char_to_new: HashMap<char, u16>,
    to_unicode: HashMap<u16, char>,
}

impl<'a> FontSubset<'a> {
    fn new(face: &'a SfntFace<'a>) -> Self {
        let mut orig_to_new = HashMap::new();
        orig_to_new.insert(0, 0);
        Self {
            face,
            orig_gids: vec![0],
            orig_to_new,
            char_to_new: HashMap::new(),
            to_unicode: HashMap::new(),
        }
    }

    fn ensure_glyph_closure(&mut self, root_orig_gid: u16) -> Result<u16, &'static str> {
        let root_new = if let Some(&existing) = self.orig_to_new.get(&root_orig_gid) {
            existing
        } else {
            let new_gid = u16::try_from(self.orig_gids.len()).map_err(|_| "timeline-validation")?;
            self.orig_gids.push(root_orig_gid);
            self.orig_to_new.insert(root_orig_gid, new_gid);
            new_gid
        };

        let mut work = VecDeque::new();
        let mut visited = HashSet::new();
        work.push_back(root_orig_gid);
        visited.insert(root_orig_gid);

        while let Some(gid) = work.pop_front() {
            let gbytes = self.face.glyph_bytes(gid);
            for (_, comp_gid) in composite_component_positions(gbytes) {
                if comp_gid >= self.face.num_glyphs {
                    continue;
                }
                if !self.orig_to_new.contains_key(&comp_gid) {
                    let new_gid =
                        u16::try_from(self.orig_gids.len()).map_err(|_| "timeline-validation")?;
                    self.orig_gids.push(comp_gid);
                    self.orig_to_new.insert(comp_gid, new_gid);
                }
                if visited.insert(comp_gid) {
                    work.push_back(comp_gid);
                }
            }
        }
        Ok(root_new)
    }

    fn ensure_char(&mut self, ch: char, orig_gid: u16) -> Result<u16, &'static str> {
        if let Some(&new_gid) = self.char_to_new.get(&ch) {
            return Ok(new_gid);
        }
        let new_gid = if orig_gid == 0 {
            let slot = u16::try_from(self.orig_gids.len()).map_err(|_| "timeline-validation")?;
            self.orig_gids.push(0);
            let _ = self.ensure_glyph_closure(0)?;
            slot
        } else {
            self.ensure_glyph_closure(orig_gid)?
        };
        self.char_to_new.insert(ch, new_gid);
        self.to_unicode.entry(new_gid).or_insert(ch);
        Ok(new_gid)
    }

    fn widths_1000(&self) -> Vec<i32> {
        self.orig_gids
            .iter()
            .map(|&orig_gid| {
                let (adv, _) = self.face.hmetric(orig_gid);
                self.face.scale_1000(i32::from(adv))
            })
            .collect()
    }

    fn build_tounicode_cmap(&self) -> Vec<u8> {
        let mut entries: Vec<(u16, char)> =
            self.to_unicode.iter().map(|(&g, &c)| (g, c)).collect();
        entries.sort_by_key(|(g, _)| *g);

        let mut cmap = String::from(
            "/CIDInit /ProcSet findresource begin\n\
             12 dict begin\n\
             begincmap\n\
             /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
             /CMapName /Adobe-Identity-UCS def\n\
             /CMapType 2 def\n\
             1 begincodespacerange\n\
             <0000> <FFFF>\n\
             endcodespacerange\n",
        );
        for chunk in entries.chunks(100) {
            let _ = writeln!(cmap, "{} beginbfchar", chunk.len());
            for &(gid, ch) in chunk {
                let mut buf = [0u16; 2];
                let units = ch.encode_utf16(&mut buf);
                if units.len() == 1 {
                    let _ = writeln!(cmap, "<{gid:04X}> <{:04X}>", units[0]);
                } else {
                    let _ = writeln!(cmap, "<{gid:04X}> <{:04X}{:04X}>", units[0], units[1]);
                }
            }
            cmap.push_str("endbfchar\n");
        }
        cmap.push_str(
            "endcmap\n\
             CMapName currentdict /CMap defineresource pop\n\
             end\n\
             end\n",
        );
        cmap.into_bytes()
    }

    fn build_sfnt_bytes(&self) -> Vec<u8> {
        let num_glyphs = self.orig_gids.len() as u16;
        let mut new_glyf = Vec::new();
        let mut new_loca = Vec::with_capacity((usize::from(num_glyphs) + 1) * 4);
        let mut new_hmtx = Vec::with_capacity(usize::from(num_glyphs) * 4);

        for &orig_gid in &self.orig_gids {
            let start_off = u32::try_from(new_glyf.len()).unwrap_or(u32::MAX);
            new_loca.extend_from_slice(&start_off.to_be_bytes());
            let mut gbytes = self.face.glyph_bytes(orig_gid).to_vec();
            for (pos, comp_gid) in composite_component_positions(&gbytes) {
                let mapped = self.orig_to_new.get(&comp_gid).copied().unwrap_or(0);
                if pos + 2 <= gbytes.len() {
                    let bytes = mapped.to_be_bytes();
                    gbytes[pos] = bytes[0];
                    gbytes[pos + 1] = bytes[1];
                }
            }
            while !gbytes.len().is_multiple_of(4) {
                gbytes.push(0);
            }
            new_glyf.extend_from_slice(&gbytes);

            let (adv, lsb) = self.face.hmetric(orig_gid);
            new_hmtx.extend_from_slice(&adv.to_be_bytes());
            new_hmtx.extend_from_slice(&lsb.to_be_bytes());
        }
        let end_off = u32::try_from(new_glyf.len()).unwrap_or(u32::MAX);
        new_loca.extend_from_slice(&end_off.to_be_bytes());

        let mut head = self.face.table_bytes(b"head").unwrap_or(&[]).to_vec();
        head.resize(54, 0);
        head[8..12].copy_from_slice(&0u32.to_be_bytes());
        head[50..52].copy_from_slice(&1i16.to_be_bytes());

        let mut hhea = self.face.table_bytes(b"hhea").unwrap_or(&[]).to_vec();
        hhea.resize(36, 0);
        hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

        let mut maxp = self.face.table_bytes(b"maxp").unwrap_or(&[]).to_vec();
        maxp.resize(32, 0);
        maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());

        let mut post = vec![0u8; 32];
        post[0..4].copy_from_slice(&[0x00, 0x03, 0x00, 0x00]);
        if let Some(src_post) = self.face.table_bytes(b"post") {
            if src_post.len() >= 16 {
                post[4..16].copy_from_slice(&src_post[4..16]);
            }
        }

        let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"glyf", new_glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", new_hmtx),
            (*b"loca", new_loca),
            (*b"maxp", maxp),
            (*b"post", post),
        ];
        for tag in [b"OS/2", b"cvt ", b"fpgm", b"prep"] {
            if let Some(raw) = self.face.table_bytes(tag) {
                if !raw.is_empty() {
                    tables.push((*tag, raw.to_vec()));
                }
            }
        }
        tables.sort_by_key(|(tag, _)| *tag);

        let n = tables.len();
        let entry_selector = (usize::BITS - n.leading_zeros()).saturating_sub(1);
        let search_range = (1usize << entry_selector) * 16;
        let range_shift = n * 16 - search_range;

        let mut out = Vec::new();
        out.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        out.extend_from_slice(&(n as u16).to_be_bytes());
        out.extend_from_slice(&(search_range as u16).to_be_bytes());
        out.extend_from_slice(&(entry_selector as u16).to_be_bytes());
        out.extend_from_slice(&(range_shift as u16).to_be_bytes());

        let dir_start = out.len();
        out.resize(dir_start + n * 16, 0);

        let mut head_offset = None;
        for (idx, (tag, data)) in tables.into_iter().enumerate() {
            let offset = out.len();
            if &tag == b"head" {
                head_offset = Some(offset);
            }
            let len = data.len();
            let cksum = sfnt_checksum(&data);
            out.extend_from_slice(&data);
            while !out.len().is_multiple_of(4) {
                out.push(0);
            }
            let rec_off = dir_start + idx * 16;
            out[rec_off..rec_off + 4].copy_from_slice(&tag);
            out[rec_off + 4..rec_off + 8].copy_from_slice(&cksum.to_be_bytes());
            out[rec_off + 8..rec_off + 12].copy_from_slice(&(offset as u32).to_be_bytes());
            out[rec_off + 12..rec_off + 16].copy_from_slice(&(len as u32).to_be_bytes());
        }

        if let Some(h_off) = head_offset {
            let whole_sum = sfnt_checksum(&out);
            let adj = 0xB1B0_AFBA_u32.wrapping_sub(whole_sum);
            out[h_off + 8..h_off + 12].copy_from_slice(&adj.to_be_bytes());
        }
        out
    }
}

fn sfnt_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let (chunks, rem) = data.as_chunks::<4>();
    for chunk in chunks {
        sum = sum.wrapping_add(u32::from_be_bytes(*chunk));
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 4];
        tail[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

fn read_system_font(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FONT_BYTES as u64 {
        return None;
    }
    let mut out = Vec::new();
    file.take((MAX_FONT_BYTES + 1) as u64)
        .read_to_end(&mut out)
        .ok()?;
    if out.len() > MAX_FONT_BYTES {
        return None;
    }
    Some(out)
}

fn repo_liberation_candidates() -> Vec<PathBuf> {
    let rel = Path::new("renderer/vendor/pdfjs/standard_fonts/LiberationSans-Regular.ttf");
    let mut out = vec![rel.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = Some(cwd.as_path());
        for _ in 0..4 {
            if let Some(dir) = cur {
                out.push(dir.join(rel));
                cur = dir.parent();
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cur {
                out.push(dir.join(rel));
                out.push(dir.join("Resources").join(rel));
                cur = dir.parent();
            }
        }
    }
    out
}

fn primary_font_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(target_os = "macos") {
        paths.push(PathBuf::from("/System/Library/Fonts/Supplemental/Arial.ttf"));
        paths.push(PathBuf::from("/System/Library/Fonts/SFNS.ttf"));
    } else if cfg!(target_os = "windows") {
        let root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts_dir = root.join("Fonts");
        paths.push(fonts_dir.join("segoeui.ttf"));
        paths.push(fonts_dir.join("arial.ttf"));
    } else {
        paths.push(PathBuf::from(
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ));
        paths.push(PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"));
    }
    paths.extend(repo_liberation_candidates());
    paths
}

fn cjk_font_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(target_os = "macos") {
        paths.push(PathBuf::from("/System/Library/Fonts/STHeiti Light.ttc"));
        paths.push(PathBuf::from("/System/Library/Fonts/Supplemental/Songti.ttc"));
        paths.push(PathBuf::from(
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        ));
    } else if cfg!(target_os = "windows") {
        let root = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts_dir = root.join("Fonts");
        paths.push(fonts_dir.join("msyh.ttc"));
        paths.push(fonts_dir.join("simsun.ttc"));
        paths.push(fonts_dir.join("msgothic.ttc"));
        paths.push(fonts_dir.join("malgun.ttf"));
    } else {
        paths.push(PathBuf::from(
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        ));
        paths.push(PathBuf::from("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc"));
        paths.push(PathBuf::from("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc"));
    }
    paths
}

fn load_first_valid_font(paths: &[PathBuf]) -> Option<Vec<u8>> {
    for p in paths {
        if let Some(bytes) = read_system_font(p) {
            if SfntFace::parse(&bytes).is_some() {
                return Some(bytes);
            }
        }
    }
    None
}

fn sanitize_pdf_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\t' => out.push(' '),
            '\r' => {}
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn normalize_input_lines(lines: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        for part in line.split('\n') {
            out.push(sanitize_pdf_line(part));
        }
    }
    out
}

fn is_cjk_or_ideograph(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x2E80..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x2FA1F
    )
}

#[derive(Clone)]
struct PlacedGlyph {
    slot: FontSlot,
    gid: u16,
    width_pt: f32,
}

#[derive(Clone)]
struct RunSpan {
    slot: FontSlot,
    x_pt: f32,
    gids: Vec<u16>,
}

struct PositionedLine {
    y_pt: f32,
    font_size: f32,
    runs: Vec<RunSpan>,
}

fn wrap_with_fonts(
    text: &str,
    font_size: f32,
    max_width: f32,
    primary: &SfntFace<'_>,
    fallback: Option<&SfntFace<'_>>,
    primary_sub: &mut FontSubset<'_>,
    fallback_sub: Option<&mut FontSubset<'_>>,
) -> Result<Vec<Vec<RunSpan>>, &'static str> {
    if text.is_empty() {
        return Ok(vec![Vec::new()]);
    }

    let mut fallback_sub = fallback_sub;
    let mut glyphs: Vec<(char, PlacedGlyph)> = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let p_gid = primary.lookup_gid(ch);
        if p_gid != 0 {
            let new_gid = primary_sub.ensure_char(ch, p_gid)?;
            glyphs.push((
                ch,
                PlacedGlyph {
                    slot: FontSlot::Primary,
                    gid: new_gid,
                    width_pt: primary.advance_pt(p_gid, font_size),
                },
            ));
        } else if let (Some(fb), Some(fb_sub)) = (fallback, fallback_sub.as_deref_mut()) {
            let f_gid = fb.lookup_gid(ch);
            if f_gid != 0 {
                let new_gid = fb_sub.ensure_char(ch, f_gid)?;
                glyphs.push((
                    ch,
                    PlacedGlyph {
                        slot: FontSlot::Fallback,
                        gid: new_gid,
                        width_pt: fb.advance_pt(f_gid, font_size),
                    },
                ));
                continue;
            }
            let new_gid = primary_sub.ensure_char(ch, 0)?;
            glyphs.push((
                ch,
                PlacedGlyph {
                    slot: FontSlot::Primary,
                    gid: new_gid,
                    width_pt: primary.advance_pt(0, font_size),
                },
            ));
        } else {
            let new_gid = primary_sub.ensure_char(ch, 0)?;
            glyphs.push((
                ch,
                PlacedGlyph {
                    slot: FontSlot::Primary,
                    gid: new_gid,
                    width_pt: primary.advance_pt(0, font_size),
                },
            ));
        }
    }

    let mut lines = Vec::new();
    let mut idx = 0usize;
    while idx < glyphs.len() {
        let mut width = 0.0f32;
        let mut last_space: Option<usize> = None;
        let mut last_soft_break: Option<usize> = None;
        let mut end = idx;

        while end < glyphs.len() {
            let (ch, ref g) = glyphs[end];
            if end > idx && width + g.width_pt > max_width {
                break;
            }
            width += g.width_pt;
            if ch == ' ' {
                last_space = Some(end);
            } else if is_cjk_or_ideograph(ch) {
                last_soft_break = Some(end + 1);
            }
            end += 1;
        }

        let (slice_end, next_idx) = if end >= glyphs.len() {
            (glyphs.len(), glyphs.len())
        } else if glyphs[end].0 == ' ' {
            (end, end + 1)
        } else if let Some(sp) = last_space {
            (sp, sp + 1)
        } else if let Some(soft) = last_soft_break.filter(|&b| b > idx) {
            (soft, soft)
        } else {
            let safe_end = end.max(idx + 1);
            (safe_end, safe_end)
        };

        lines.push(build_run_spans(&glyphs[idx..slice_end]));
        idx = next_idx;
    }

    if lines.is_empty() {
        lines.push(Vec::new());
    }
    Ok(lines)
}

fn build_run_spans(slice: &[(char, PlacedGlyph)]) -> Vec<RunSpan> {
    let mut spans: Vec<RunSpan> = Vec::new();
    let mut x = MARGIN;
    for (_, g) in slice {
        if let Some(last) = spans.last_mut().filter(|s| s.slot == g.slot) {
            last.gids.push(g.gid);
        } else {
            spans.push(RunSpan {
                slot: g.slot,
                x_pt: x,
                gids: vec![g.gid],
            });
        }
        x += g.width_pt;
    }
    spans
}

fn paginate_lines(
    title: &str,
    body_lines: &[String],
    primary: &SfntFace<'_>,
    fallback: Option<&SfntFace<'_>>,
    primary_sub: &mut FontSubset<'_>,
    fallback_sub: Option<&mut FontSubset<'_>>,
) -> Result<Vec<Vec<PositionedLine>>, &'static str> {
    let mut fallback_sub = fallback_sub;
    let mut header_runs = wrap_with_fonts(
        title,
        HEADER_FONT_SIZE,
        CONTENT_WIDTH,
        primary,
        fallback,
        primary_sub,
        fallback_sub.as_deref_mut(),
    )?;
    let header_line = header_runs.drain(..).next().unwrap_or_default();

    let mut wrapped_body = Vec::new();
    for line in body_lines {
        wrapped_body.extend(wrap_with_fonts(
            line,
            BODY_FONT_SIZE,
            CONTENT_WIDTH,
            primary,
            fallback,
            primary_sub,
            fallback_sub.as_deref_mut(),
        )?);
    }

    let lines_per_page =
        (((BODY_START_Y - BODY_MIN_Y) / BODY_LINE_HEIGHT).floor() as usize + 1).max(1);
    let total_pages = wrapped_body.len().div_ceil(lines_per_page).max(1);

    let mut pages = Vec::with_capacity(total_pages);
    for page_idx in 0..total_pages {
        let mut page_lines = Vec::new();
        page_lines.push(PositionedLine {
            y_pt: HEADER_Y,
            font_size: HEADER_FONT_SIZE,
            runs: header_line.clone(),
        });

        let start = page_idx * lines_per_page;
        let end = (start + lines_per_page).min(wrapped_body.len());
        for (row, spans) in wrapped_body[start..end].iter().enumerate() {
            if spans.is_empty() {
                continue;
            }
            page_lines.push(PositionedLine {
                y_pt: BODY_START_Y - (row as f32) * BODY_LINE_HEIGHT,
                font_size: BODY_FONT_SIZE,
                runs: spans.clone(),
            });
        }

        let footer_text = format!("Page {} of {total_pages}", page_idx + 1);
        let footer_runs = wrap_with_fonts(
            &footer_text,
            FOOTER_FONT_SIZE,
            CONTENT_WIDTH,
            primary,
            fallback,
            primary_sub,
            fallback_sub.as_deref_mut(),
        )?;
        page_lines.push(PositionedLine {
            y_pt: FOOTER_Y,
            font_size: FOOTER_FONT_SIZE,
            runs: footer_runs.into_iter().next().unwrap_or_default(),
        });
        pages.push(page_lines);
    }
    Ok(pages)
}

fn render_page_stream(lines: &[PositionedLine]) -> Vec<u8> {
    let mut s = String::new();
    for line in lines {
        if line.runs.is_empty() {
            continue;
        }
        s.push_str("BT\n");
        for run in &line.runs {
            if run.gids.is_empty() {
                continue;
            }
            let _ = write!(
                s,
                "{} {:.2} Tf 1 0 0 1 {:.2} {:.2} Tm <",
                run.slot.resource_name(),
                line.font_size,
                run.x_pt,
                line.y_pt
            );
            for gid in &run.gids {
                let _ = write!(s, "{gid:04X}");
            }
            s.push_str("> Tj\n");
        }
        s.push_str("ET\n");
    }
    s.into_bytes()
}

fn assemble_pdf(objects: Vec<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets = Vec::with_capacity(objects.len());
    for (idx, body) in objects.into_iter().enumerate() {
        offsets.push(out.len());
        let obj_num = idx + 1;
        let _ = writeln!(AsciiWriter(&mut out), "{obj_num} 0 obj");
        out.extend_from_slice(&body);
        if !body.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(b"endobj\n");
    }
    let xref_offset = out.len();
    let count = offsets.len() + 1;
    let _ = writeln!(
        AsciiWriter(&mut out),
        "xref\n0 {count}\n0000000000 65535 f "
    );
    for off in offsets {
        let _ = writeln!(AsciiWriter(&mut out), "{off:010} 00000 n ");
    }
    let _ = writeln!(
        AsciiWriter(&mut out),
        "trailer << /Size {count} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF"
    );
    out
}

struct AsciiWriter<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for AsciiWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

fn push_font_objects(
    objects: &mut Vec<Vec<u8>>,
    base_name: &str,
    face: &SfntFace<'_>,
    subset: &FontSubset<'_>,
) -> usize {
    let type0_id = objects.len() + 1;
    let cid_id = type0_id + 1;
    let desc_id = type0_id + 2;
    let font_file_id = type0_id + 3;
    let tounicode_id = type0_id + 4;

    let widths = subset.widths_1000();
    let mut w_str = String::from("[ 0 [");
    for (i, w) in widths.iter().enumerate() {
        if i > 0 {
            w_str.push(' ');
        }
        let _ = write!(w_str, "{w}");
    }
    w_str.push_str("] ]");

    let x_min = face.scale_1000(i32::from(face.bbox[0]));
    let y_min = face.scale_1000(i32::from(face.bbox[1]));
    let x_max = face.scale_1000(i32::from(face.bbox[2]));
    let y_max = face.scale_1000(i32::from(face.bbox[3]));
    let ascent = face.scale_1000(i32::from(face.ascender));
    let descent = face.scale_1000(i32::from(face.descender));
    let cap_height = (ascent * 7 / 10).max(500);

    objects.push(
        format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /{base_name} /Encoding /Identity-H /DescendantFonts [{cid_id} 0 R] /ToUnicode {tounicode_id} 0 R >>"
        )
        .into_bytes(),
    );
    objects.push(
        format!(
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{base_name} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {desc_id} 0 R /DW 1000 /W {w_str} /CIDToGIDMap /Identity >>"
        )
        .into_bytes(),
    );
    objects.push(
        format!(
            "<< /Type /FontDescriptor /FontName /{base_name} /Flags 4 /FontBBox [{x_min} {y_min} {x_max} {y_max}] /ItalicAngle 0 /Ascent {ascent} /Descent {descent} /CapHeight {cap_height} /StemV 80 /FontFile2 {font_file_id} 0 R >>"
        )
        .into_bytes(),
    );

    let sfnt = subset.build_sfnt_bytes();
    let mut font_stream = format!(
        "<< /Length {} /Length1 {} >>\nstream\n",
        sfnt.len(),
        sfnt.len()
    )
    .into_bytes();
    font_stream.extend_from_slice(&sfnt);
    font_stream.extend_from_slice(b"\nendstream");
    objects.push(font_stream);

    let cmap = subset.build_tounicode_cmap();
    let mut cmap_stream = format!("<< /Length {} >>\nstream\n", cmap.len()).into_bytes();
    cmap_stream.extend_from_slice(&cmap);
    cmap_stream.extend_from_slice(b"\nendstream");
    objects.push(cmap_stream);

    type0_id
}

fn export_with_faces(
    title: &str,
    body_lines: &[String],
    primary: &SfntFace<'_>,
    fallback: Option<&SfntFace<'_>>,
) -> Result<Vec<u8>, &'static str> {
    let mut primary_sub = FontSubset::new(primary);
    let mut fallback_sub = fallback.map(FontSubset::new);

    let pages = paginate_lines(
        title,
        body_lines,
        primary,
        fallback,
        &mut primary_sub,
        fallback_sub.as_mut(),
    )?;

    let mut objects: Vec<Vec<u8>> = vec![Vec::new(), Vec::new()];
    let f1_id = push_font_objects(&mut objects, "AAAAAA+MorrowSans", primary, &primary_sub);
    let f2_id = match (fallback, fallback_sub.as_ref()) {
        (Some(fb), Some(sub)) if sub.orig_gids.len() > 1 => {
            Some(push_font_objects(&mut objects, "AAAAAB+MorrowCJK", fb, sub))
        }
        _ => None,
    };

    let font_res = match f2_id {
        Some(id2) => format!("<< /Font << /F1 {f1_id} 0 R /F2 {id2} 0 R >> >>"),
        None => format!("<< /Font << /F1 {f1_id} 0 R >> >>"),
    };

    let mut page_ids = Vec::with_capacity(pages.len());
    for page in &pages {
        let page_id = objects.len() + 1;
        let stream_id = page_id + 1;
        page_ids.push(page_id);
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Contents {stream_id} 0 R /Resources {font_res} >>",
                PAGE_WIDTH as i32,
                PAGE_HEIGHT as i32,
            )
            .into_bytes(),
        );
        let content = render_page_stream(page);
        let mut stream_obj = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream_obj.extend_from_slice(&content);
        stream_obj.extend_from_slice(b"\nendstream");
        objects.push(stream_obj);
    }

    let kids: String = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    objects[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
    objects[1] = format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", page_ids.len()).into_bytes();

    Ok(assemble_pdf(objects))
}

fn char_to_winansi(ch: char) -> u8 {
    match ch {
        '\u{20AC}' => 0x80,
        '\u{201A}' => 0x82,
        '\u{0192}' => 0x83,
        '\u{201E}' => 0x84,
        '\u{2026}' => 0x85,
        '\u{2020}' => 0x86,
        '\u{2021}' => 0x87,
        '\u{02C6}' => 0x88,
        '\u{2030}' => 0x89,
        '\u{0160}' => 0x8A,
        '\u{2039}' => 0x8B,
        '\u{0152}' => 0x8C,
        '\u{017D}' => 0x8E,
        '\u{2018}' => 0x91,
        '\u{2019}' => 0x92,
        '\u{201C}' => 0x93,
        '\u{201D}' => 0x94,
        '\u{2022}' => 0x95,
        '\u{2013}' => 0x96,
        '\u{2014}' => 0x97,
        '\u{02DC}' => 0x98,
        '\u{2122}' => 0x99,
        '\u{0161}' => 0x9A,
        '\u{203A}' => 0x9B,
        '\u{0153}' => 0x9C,
        '\u{017E}' => 0x9E,
        '\u{0178}' => 0x9F,
        c if (0x20..=0x7E).contains(&(c as u32)) => c as u8,
        c if (0xA0..=0xFF).contains(&(c as u32)) => c as u8,
        _ => b'?',
    }
}

fn winansi_char_width(byte: u8, font_size: f32) -> f32 {
    let unit = match byte {
        b' ' | b'i' | b'l' | b'I' | b'.' | b',' | b':' | b';' | b'\'' | b'!' | b'|' => 278.0,
        b'f' | b'j' | b'r' | b't' | b'(' | b')' | b'[' | b']' | b'-' | b'/' => 333.0,
        b'm' | b'w' | b'M' | b'W' | b'@' | b'%' => 833.0,
        b'A'..=b'Z' => 667.0,
        _ => 556.0,
    };
    unit * font_size / 1000.0
}

fn wrap_winansi_line(text: &str, font_size: f32, max_width: f32) -> Vec<Vec<u8>> {
    if text.is_empty() {
        return vec![Vec::new()];
    }
    let bytes: Vec<u8> = text.chars().map(char_to_winansi).collect();
    let mut lines = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let mut width = 0.0f32;
        let mut last_space: Option<usize> = None;
        let mut end = idx;
        while end < bytes.len() {
            let b = bytes[end];
            let w = winansi_char_width(b, font_size);
            if end > idx && width + w > max_width {
                break;
            }
            width += w;
            if b == b' ' {
                last_space = Some(end);
            }
            end += 1;
        }
        let (slice_end, next_idx) = if end >= bytes.len() {
            (bytes.len(), bytes.len())
        } else if bytes[end] == b' ' {
            (end, end + 1)
        } else if let Some(sp) = last_space {
            (sp, sp + 1)
        } else {
            let safe_end = end.max(idx + 1);
            (safe_end, safe_end)
        };
        lines.push(bytes[idx..slice_end].to_vec());
        idx = next_idx;
    }
    lines
}

fn append_pdf_literal_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'(');
    for &b in bytes {
        match b {
            b'\\' | b'(' | b')' => {
                out.push(b'\\');
                out.push(b);
            }
            _ => out.push(b),
        }
    }
    out.push(b')');
}

fn export_winansi_fallback(title: &str, body_lines: &[String]) -> Vec<u8> {
    let header_bytes = wrap_winansi_line(title, HEADER_FONT_SIZE, CONTENT_WIDTH)
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut wrapped_body = Vec::new();
    for line in body_lines {
        wrapped_body.extend(wrap_winansi_line(line, BODY_FONT_SIZE, CONTENT_WIDTH));
    }
    let lines_per_page =
        (((BODY_START_Y - BODY_MIN_Y) / BODY_LINE_HEIGHT).floor() as usize + 1).max(1);
    let total_pages = wrapped_body.len().div_ceil(lines_per_page).max(1);

    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        Vec::new(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    ];

    let mut page_ids = Vec::with_capacity(total_pages);
    for page_idx in 0..total_pages {
        let page_id = objects.len() + 1;
        let stream_id = page_id + 1;
        page_ids.push(page_id);
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Contents {stream_id} 0 R /Resources << /Font << /F1 3 0 R >> >> >>",
                PAGE_WIDTH as i32,
                PAGE_HEIGHT as i32,
            )
            .into_bytes(),
        );

        let mut content = Vec::new();
        if !header_bytes.is_empty() {
            let _ = write!(
                AsciiWriter(&mut content),
                "BT /F1 {HEADER_FONT_SIZE:.2} Tf {MARGIN:.2} {HEADER_Y:.2} Td "
            );
            append_pdf_literal_bytes(&mut content, &header_bytes);
            content.extend_from_slice(b" Tj ET\n");
        }

        let start = page_idx * lines_per_page;
        let end = (start + lines_per_page).min(wrapped_body.len());
        for (row, line_bytes) in wrapped_body[start..end].iter().enumerate() {
            if line_bytes.is_empty() {
                continue;
            }
            let y = BODY_START_Y - (row as f32) * BODY_LINE_HEIGHT;
            let _ = write!(
                AsciiWriter(&mut content),
                "BT /F1 {BODY_FONT_SIZE:.2} Tf {MARGIN:.2} {y:.2} Td "
            );
            append_pdf_literal_bytes(&mut content, line_bytes);
            content.extend_from_slice(b" Tj ET\n");
        }

        let footer = format!("Page {} of {total_pages}", page_idx + 1);
        let _ = write!(
            AsciiWriter(&mut content),
            "BT /F1 {FOOTER_FONT_SIZE:.2} Tf {MARGIN:.2} {FOOTER_Y:.2} Td "
        );
        append_pdf_literal_bytes(&mut content, footer.as_bytes());
        content.extend_from_slice(b" Tj ET\n");

        let mut stream_obj = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream_obj.extend_from_slice(&content);
        stream_obj.extend_from_slice(b"\nendstream");
        objects.push(stream_obj);
    }

    let kids: String = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    objects[1] = format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", page_ids.len()).into_bytes();
    assemble_pdf(objects)
}

pub fn export_pdf_bytes_with_font_data(
    doc: &Value,
    font_data: &[&[u8]],
) -> Result<Vec<u8>, &'static str> {
    let raw_lines = plain_lines(doc)?;
    let title = sanitize_pdf_line(doc["title"].as_str().unwrap_or("Timeline"));
    let body_lines = normalize_input_lines(raw_lines);

    let parsed: Vec<SfntFace<'_>> = font_data
        .iter()
        .filter_map(|bytes| SfntFace::parse(bytes))
        .collect();
    let Some(primary) = parsed.first() else {
        return Ok(export_winansi_fallback(&title, &body_lines));
    };
    let fallback = parsed.get(1);
    export_with_faces(&title, &body_lines, primary, fallback)
}

static PRIMARY_FONT_CACHE: OnceLock<Option<Vec<u8>>> = OnceLock::new();
static CJK_FONT_CACHE: OnceLock<Option<Vec<u8>>> = OnceLock::new();

fn cached_primary_font() -> Option<&'static [u8]> {
    PRIMARY_FONT_CACHE
        .get_or_init(|| load_first_valid_font(&primary_font_paths()))
        .as_deref()
}

fn cached_cjk_font() -> Option<&'static [u8]> {
    CJK_FONT_CACHE
        .get_or_init(|| load_first_valid_font(&cjk_font_paths()))
        .as_deref()
}

pub fn export_pdf_bytes(doc: &Value) -> Result<Vec<u8>, &'static str> {
    let raw_lines = plain_lines(doc)?;
    let title = sanitize_pdf_line(doc["title"].as_str().unwrap_or("Timeline"));
    let body_lines = normalize_input_lines(raw_lines);

    let Some(primary_bytes) = cached_primary_font() else {
        return Ok(export_winansi_fallback(&title, &body_lines));
    };
    let Some(primary) = SfntFace::parse(primary_bytes) else {
        return Ok(export_winansi_fallback(&title, &body_lines));
    };

    let needs_fallback = title
        .chars()
        .chain(body_lines.iter().flat_map(|line| line.chars()))
        .any(|ch| primary.lookup_gid(ch) == 0);

    let fallback_bytes = if needs_fallback {
        cached_cjk_font()
    } else {
        None
    };
    let fallback = fallback_bytes.and_then(SfntFace::parse);

    export_with_faces(&title, &body_lines, &primary, fallback.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).rposition(|w| w == needle)
    }

    fn parse_xref_and_verify_offsets(pdf: &[u8]) -> (usize, HashMap<usize, usize>) {
        assert!(pdf.starts_with(b"%PDF-1.4\n"));
        let startxref_pos = rfind_subslice(pdf, b"startxref\n").expect("missing startxref");
        let after = std::str::from_utf8(&pdf[startxref_pos + b"startxref\n".len()..])
            .expect("ascii startxref");
        let xref_offset: usize = after
            .lines()
            .next()
            .expect("xref offset line")
            .trim()
            .parse()
            .expect("numeric xref offset");
        assert!(pdf[xref_offset..].starts_with(b"xref\n"));

        let xref_section =
            std::str::from_utf8(&pdf[xref_offset..startxref_pos]).expect("ascii xref");
        let mut lines = xref_section.lines();
        assert_eq!(lines.next(), Some("xref"));
        let header = lines.next().expect("xref range");
        let mut parts = header.split_whitespace();
        assert_eq!(parts.next(), Some("0"));
        let count: usize = parts.next().unwrap().parse().unwrap();

        let mut offsets = HashMap::new();
        for obj_num in 0..count {
            let line = lines.next().expect("xref entry");
            if obj_num == 0 {
                assert!(line.starts_with("0000000000 65535 f"));
                continue;
            }
            assert!(line.ends_with("00000 n ") || line.ends_with("00000 n"));
            let off: usize = line[..10].parse().unwrap();
            let prefix = format!("{obj_num} 0 obj\n");
            assert!(
                pdf.get(off..off + prefix.len()) == Some(prefix.as_bytes()),
                "xref offset {off} mismatch for object {obj_num}"
            );
            offsets.insert(obj_num, off);
        }
        (count, offsets)
    }

    fn object_slice(pdf: &[u8], off: usize) -> &[u8] {
        let tail = &pdf[off..];
        let needle = b"\nendobj\n";
        let end = find_subslice(tail, needle).expect("endobj");
        &tail[..end]
    }

    fn extract_pages_count(pdf: &[u8], obj2_off: usize) -> usize {
        let obj2 = String::from_utf8_lossy(object_slice(pdf, obj2_off));
        let idx = obj2.find("/Count ").expect("missing /Count");
        let rest = &obj2[idx + "/Count ".len()..];
        rest.split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn parse_cmap_stream(slice: &[u8]) -> HashMap<String, String> {
        let mut map = HashMap::new();
        let s = String::from_utf8_lossy(slice);
        if !s.contains("begincmap") || !s.contains("beginbfchar") {
            return map;
        }
        for line in s.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('<') {
                continue;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() != 2 {
                continue;
            }
            let gid_hex = parts[0].trim_matches(|c| c == '<' || c == '>').to_string();
            let u_hex = parts[1].trim_matches(|c| c == '<' || c == '>');
            let units: Vec<u16> = (0..u_hex.len())
                .step_by(4)
                .filter_map(|i| u16::from_str_radix(u_hex.get(i..i + 4)?, 16).ok())
                .collect();
            if let Ok(decoded) = String::from_utf16(&units) {
                map.insert(gid_hex, decoded);
            }
        }
        map
    }

    fn extract_ref_after(text: &str, key: &str) -> Option<usize> {
        let idx = text.find(key)?;
        let rest = text[idx + key.len()..].trim_start();
        rest.split_whitespace().next()?.parse().ok()
    }

    fn parse_font_tounicode_maps(
        pdf: &[u8],
        offsets: &HashMap<usize, usize>,
    ) -> HashMap<String, HashMap<String, String>> {
        // Locate page 1's /Resources << /Font << /F1 X 0 R /F2 Y 0 R >> >>
        let mut font_maps = HashMap::new();
        for &off in offsets.values() {
            let s = String::from_utf8_lossy(object_slice(pdf, off));
            if !s.contains("/Type /Page") || s.contains("/Type /Pages") {
                continue;
            }
            for slot in ["/F1 ", "/F2 "] {
                if let Some(font_id) = extract_ref_after(&s, slot) {
                    let f_dict = String::from_utf8_lossy(object_slice(pdf, offsets[&font_id]));
                    if let Some(cmap_id) = extract_ref_after(&f_dict, "/ToUnicode ") {
                        let cmap_map = parse_cmap_stream(object_slice(pdf, offsets[&cmap_id]));
                        font_maps.insert(slot.trim().to_string(), cmap_map);
                    }
                }
            }
            break;
        }
        font_maps
    }

    fn decode_last_page_text(
        pdf: &[u8],
        offsets: &HashMap<usize, usize>,
        tounicode_by_font: &HashMap<String, HashMap<String, String>>,
    ) -> String {
        let max_obj = *offsets.keys().max().unwrap();
        let last_stream_obj = String::from_utf8_lossy(object_slice(pdf, offsets[&max_obj]));
        let stream_start = last_stream_obj.find("stream\n").unwrap() + "stream\n".len();
        let stream_end = last_stream_obj.rfind("\nendstream").unwrap();
        let content = &last_stream_obj[stream_start..stream_end];

        let mut decoded = String::new();
        for line in content.lines() {
            if line == "ET" {
                decoded.push('\n');
                continue;
            }
            let font_slot = if line.starts_with("/F2 ") {
                "/F2"
            } else if line.starts_with("/F1 ") {
                "/F1"
            } else {
                continue;
            };
            let Some(cmap) = tounicode_by_font.get(font_slot) else {
                continue;
            };
            if let (Some(lt), Some(gt)) = (line.find('<'), line.rfind('>')) {
                let hex = &line[lt + 1..gt];
                for i in (0..hex.len()).step_by(4) {
                    if let Some(chunk) = hex.get(i..i + 4) {
                        if let Some(ch) = cmap.get(chunk) {
                            decoded.push_str(ch);
                        }
                    }
                }
            }
        }
        decoded
    }

    fn make_long_multilingual_timeline_doc() -> Value {
        let mut events = Vec::new();
        let mut threads = Vec::new();
        for i in 0..18 {
            let tid = format!("thr-{i}");
            let mid = format!("msg-{i:03}");
            let summary = if i == 17 {
                "FINAL_SENTINEL_專案時間線核對_日本語テスト_Café_résumé_🌱_END".to_string()
            } else {
                format!(
                    "條目 {i}: 專案時間線核對 · 项目时间线核对 · 日本語確認 · Café résumé naïve · 🌱 · https://example.invalid/{}",
                    "segment-".repeat(14)
                )
            };
            threads.push(json!({ "thread_id": tid, "selected_message_count": 1 }));
            events.push(json!({
                "event_id": format!("ev-{i:03}"),
                "source_thread_id": format!("thr-{i}"),
                "source_message_id": mid,
                "occurred_at": format!("2026-12-{:02}T10:00:00Z", (i % 20) + 1),
                "date_source": "header",
                "from": { "name": "測試寄件人 Café", "address": "sender@example.invalid" },
                "to": [{ "name": "收件人 日本語", "address": "rcpt@example.invalid" }],
                "cc": [],
                "summary": summary,
                "open_actions": [format!("Action {i}: 核對合約條款 與 https://example.invalid/{}", "x".repeat(95))],
                "unclear": [format!("Unclear {i}: 確認日文進度 日本語テスト")]
            }));
        }
        json!({
            "$schema": "urn:morrow-mail:timeline:1.0.0",
            "schema_version": "1.0.0",
            "timeline_id": "tl-r5-pdf-multipage",
            "title": "專案時間線核對 · Café Timeline 🌱",
            "generated_at": "2026-12-14T00:00:00Z",
            "display_timezone": "Asia/Hong_Kong",
            "source_threads": threads,
            "coverage": {
                "selected_message_count": 18,
                "included_message_count": 18,
                "omitted_message_count": 0,
                "selection_truncated": false
            },
            "events": events
        })
    }

    #[test]
    fn r5_a1_export_pdf_multipage_utf8_cjk_emoji_and_tounicode_roundtrip() {
        let doc = make_long_multilingual_timeline_doc();
        assert!(plain_lines(&doc).unwrap().len() > 120);

        // 1. OS runtime font export (macOS Arial + STHeiti Light / Linux Liberation + CJK).
        let pdf = export_pdf_bytes(&doc).expect("export_pdf_bytes");
        assert!(
            pdf.len() < 256 * 1024,
            "expected compact subset PDF < 256 KiB, got {} bytes",
            pdf.len()
        );
        let (_, offsets) = parse_xref_and_verify_offsets(&pdf);
        let page_count = extract_pages_count(&pdf, offsets[&2]);
        assert!(page_count >= 2, "expected multi-page PDF, got {page_count}");

        let full_text = String::from_utf8_lossy(&pdf);
        assert!(full_text.contains("/Subtype /Type0"));
        assert!(full_text.contains("/Encoding /Identity-H"));
        assert!(full_text.contains("/Subtype /CIDFontType2"));
        assert!(full_text.contains("/CIDToGIDMap /Identity"));
        assert!(full_text.contains("/ToUnicode"));

        // 🌱 (U+1F331) encodes as UTF-16BE surrogate pair D83CDF31; 專 (U+5C08) as 5C08.
        assert!(
            full_text.contains("<D83CDF31>"),
            "missing UTF-16BE surrogate pair D83CDF31 for 🌱 in ToUnicode CMap"
        );
        assert!(
            full_text.contains("<5C08>"),
            "missing UTF-16BE mapping 5C08 for 專 in ToUnicode CMap"
        );

        let tounicode = parse_font_tounicode_maps(&pdf, &offsets);
        let last_page_decoded = decode_last_page_text(&pdf, &offsets, &tounicode);
        assert!(
            last_page_decoded.contains("FINAL_SENTINEL_專案時間線核對_日本語テスト_Café_résumé_🌱_END"),
            "final summary missing from last page content stream: {last_page_decoded}"
        );
        assert!(
            last_page_decoded.contains("Source: thr-17 / msg-017"),
            "final line missing from last page content stream: {last_page_decoded}"
        );
        assert!(
            last_page_decoded.contains(&format!("Page {page_count} of {page_count}")),
            "missing Page X of Y footer on last page: {last_page_decoded}"
        );

        // 2. Deterministic LiberationSans-Regular.ttf font data injection.
        let lib_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../renderer/vendor/pdfjs/standard_fonts/LiberationSans-Regular.ttf");
        let lib_bytes = std::fs::read(&lib_path).expect("read LiberationSans-Regular.ttf");
        let lib_pdf = export_pdf_bytes_with_font_data(&doc, &[&lib_bytes]).unwrap();
        let (_, lib_offsets) = parse_xref_and_verify_offsets(&lib_pdf);
        assert!(extract_pages_count(&lib_pdf, lib_offsets[&2]) >= 2);
        assert!(String::from_utf8_lossy(&lib_pdf).contains("<D83CDF31>"));

        // 3. Extreme empty-font sandbox fallback produces valid multi-page WinAnsi Helvetica PDF.
        let fallback_pdf = export_pdf_bytes_with_font_data(&doc, &[]).unwrap();
        let (_, fb_offsets) = parse_xref_and_verify_offsets(&fallback_pdf);
        let fb_pages = extract_pages_count(&fallback_pdf, fb_offsets[&2]);
        assert!(fb_pages >= 2);
        let fb_text = String::from_utf8_lossy(&fallback_pdf);
        assert!(fb_text.contains("/WinAnsiEncoding"));
        assert!(fb_text.contains("Source: thr-17 / msg-017"));
        assert!(fb_text.contains(&format!("Page {fb_pages} of {fb_pages}")));
    }

    #[test]
    fn w8_pdf_font_cache_reuses_static_bytes_across_exports() {
        let p1 = cached_primary_font().expect("primary font must load");
        let p2 = cached_primary_font().expect("primary font must remain cached");
        assert!(
            std::ptr::eq(p1.as_ptr(), p2.as_ptr()) && p1.len() == p2.len(),
            "primary font cache must reuse the same static byte slice"
        );

        let c1 = cached_cjk_font();
        let c2 = cached_cjk_font();
        assert_eq!(c1.map(|s| (s.as_ptr(), s.len())), c2.map(|s| (s.as_ptr(), s.len())));

        let doc = make_long_multilingual_timeline_doc();
        let pdf1 = export_pdf_bytes(&doc).expect("first cached export");
        let pdf2 = export_pdf_bytes(&doc).expect("second cached export");
        assert_eq!(pdf1, pdf2, "cached font exports must be deterministic");
    }
}
