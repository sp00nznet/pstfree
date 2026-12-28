//! Rebuild a heap for the size of block a PST has.
//!
//! A heap is how every property context and every table is stored, and it is carved into
//! pages, one a block. An Outlook 2013 OST's blocks hold 65512 bytes and a PST's hold
//! 8176, so a busy folder's contents table arrives as a heap page eight times too big.
//! Cutting it at 8176 is not a smaller heap, it is rubble: each heap page starts with the
//! offset of its own allocation map, and the second piece starts with whatever bytes were
//! there. SCANPST says `bad ibHnpm`, then `80040900`, and gives up on the whole file.
//! Reported, with the logs that show it, by @SovereignJPC in issue #1 and @Ganesh8787 in
//! issue #3.
//!
//! So a heap that does not fit is taken apart into what it *means* — a list of properties,
//! or columns and rows and a row index — and written again from scratch. That needs every
//! heap id in it rewritten, which is why it is done here, by something that knows where
//! they all are, and not by whatever copies blocks. A heap that already fits is not
//! touched: it goes across byte for byte, as it always has.
//!
//! Two things around the heap change with it. A table's rows, when they are out in a
//! subnode, may not straddle two blocks, so those are re-packed by whole rows. And every
//! other stream is laid out in full 8176-byte blocks with one short one at the end,
//! because a short block in the middle is another thing SCANPST objects to.

use crate::convert::{Loaded, MAX_DATA};
use crate::ltp::{bth_at, is_inline, points_out, Heap, CLIENT_SIG_PC, CLIENT_SIG_TC};
use crate::ndb::{u16le, u32le};
use crate::repair::{put16, put32};
use std::collections::BTreeMap;

/// The biggest single allocation a PST heap may hold. Anything larger lives in a subnode.
/// MS-PST 2.3.1.
const MAX_ALLOC: usize = 3580;
/// `hidIndex` is 11 bits and 1-based. MS-PST 2.3.1.1.
const MAX_INDEX: usize = 2047;
/// The node type for a subnode that holds one property's value or a table's rows.
const NID_TYPE_LTP: u32 = 0x1F;

/// Where a property's value lives: in the record itself, in the heap, or in a subnode.
pub(crate) enum Hnid {
    Inline(u32),
    Heap(Vec<u8>),
    Sub(u32),
}

/// A property context's records as they are stored: each one's type and where its value
/// lives, with heap values copied out and subnode values left as references. Nothing is
/// decoded, so writing these back with [`pc`] changes nothing that was not changed.
pub(crate) type Props = BTreeMap<u16, (u16, Hnid)>;

pub(crate) fn raw_props(heap: &Heap) -> Result<Props, String> {
    let (_, _, records) = bth_at(heap, heap.user_root)?;
    let mut props = Props::new();
    for r in records.iter().filter(|r| r.len() >= 8) {
        let (id, ptype, raw) = (u16le(r, 0), u16le(r, 2), u32le(r, 4));
        let v = if is_inline(ptype) {
            Hnid::Inline(raw)
        } else if raw & 0x1F == 0 {
            Hnid::Heap(heap.item(raw)?.to_vec())
        } else {
            Hnid::Sub(raw)
        };
        props.insert(id, (ptype, v));
    }
    Ok(props)
}

/// A heap being written, a PST-sized page at a time.
struct Build {
    /// Each page's allocations, in order.
    pages: Vec<Vec<Vec<u8>>>,
    subs: Vec<(u32, Loaded)>,
    /// The next free subnode index, past every one the node already uses.
    next_sub: u32,
}

/// What a heap page starts with: the heap's own header on the first, a fill-level map on
/// the ninth and every 128th after that, and just the map's offset on the rest.
/// MS-PST 2.3.1.2 to 2.3.1.4.
fn head_len(page: usize) -> usize {
    match page {
        0 => 12,
        p if p >= 8 && (p - 8).is_multiple_of(128) => 66,
        _ => 2,
    }
}

/// How many bytes a page takes with these allocations, map and all.
fn page_len(page: usize, bytes: usize, count: usize) -> usize {
    (head_len(page) + bytes).next_multiple_of(2) + 4 + 2 * (count + 1)
}

impl Build {
    fn new(subs: Vec<(u32, Loaded)>) -> Build {
        let next_sub = subs.iter().map(|(k, _)| (k >> 5) + 1).max().unwrap_or(1);
        Build {
            pages: vec![Vec::new()],
            subs,
            next_sub,
        }
    }

    /// Store some bytes and return the heap id that now names them.
    fn alloc(&mut self, b: &[u8]) -> Result<u32, String> {
        if b.is_empty() {
            return Ok(0);
        }
        let mut at = self.pages.len() - 1;
        let page = &self.pages[at];
        let used: usize = page.iter().map(Vec::len).sum();
        if page.len() == MAX_INDEX || page_len(at, used + b.len(), page.len() + 1) > MAX_DATA {
            self.pages.push(Vec::new());
            at += 1;
        }
        if b.len() > MAX_ALLOC || at > 0xFFFF {
            return Err("a heap came out bigger than a PST can address".into());
        }
        self.pages[at].push(b.to_vec());
        Ok((at as u32) << 16 | (self.pages[at].len() as u32) << 5)
    }

    /// Store a value wherever its size says it goes: the heap, or a subnode of its own.
    fn value(&mut self, b: &[u8]) -> Result<u32, String> {
        if b.len() <= MAX_ALLOC {
            return self.alloc(b);
        }
        self.sub(b.chunks(MAX_DATA).map(<[u8]>::to_vec).collect())
    }

    fn sub(&mut self, data: Vec<Vec<u8>>) -> Result<u32, String> {
        if self.next_sub > u32::MAX >> 5 {
            return Err("there is no subnode id left to give a value".into());
        }
        let nid = self.next_sub << 5 | NID_TYPE_LTP;
        self.next_sub += 1;
        let subs = Vec::new();
        self.subs.push((nid, Loaded { data, subs }));
        Ok(nid)
    }

    /// A B-tree on the heap over records already in key order, as many levels as it
    /// takes. Returns the heap id of its header. MS-PST 2.3.2.
    fn bth(&mut self, key: usize, ent: usize, records: &[Vec<u8>]) -> Result<u32, String> {
        // The header goes first, as Outlook puts it, and learns its root at the end.
        let header = self.alloc(&[0xB5, key as u8, ent as u8, 0, 0, 0, 0, 0])?;
        let mut level = 0u8;
        let mut entries = records.to_vec();
        let mut root = 0;
        while !entries.is_empty() {
            let mut above = Vec::new();
            for leaf in entries.chunks(MAX_ALLOC / entries[0].len()) {
                root = self.alloc(&leaf.concat())?;
                above.push([&leaf[0][..key], &root.to_le_bytes()].concat());
            }
            if above.len() == 1 {
                break;
            }
            entries = above;
            level += 1;
        }
        let h = self.at(header);
        h[3] = level;
        put32(h, 4, root);
        Ok(header)
    }

    /// An allocation just made, to fill in something that was not known yet.
    fn at(&mut self, hid: u32) -> &mut Vec<u8> {
        &mut self.pages[(hid >> 16) as usize][(hid >> 5 & 0x7FF) as usize - 1]
    }

    /// Lay the pages out as blocks, with the heap's root and every fill level in place.
    fn finish(self, client: u8, root: u32) -> Loaded {
        let last = self.pages.len() - 1;
        let mut fill = Vec::new();
        let mut data = Vec::new();
        for (i, page) in self.pages.iter().enumerate() {
            let mut b = vec![0u8; head_len(i)];
            let mut offsets = vec![b.len() as u16];
            for a in page {
                b.extend_from_slice(a);
                offsets.push(b.len() as u16);
            }
            let map_len = 4 + 2 * offsets.len();
            let end = b.len().next_multiple_of(2);
            fill.push(fill_level(MAX_DATA - map_len - end));
            // The map closes the page. Every block of a stream but the last is full, so on
            // those the map sits at the very end and the free space goes before it.
            b.resize(if i == last { end } else { MAX_DATA - map_len }, 0);
            let map = b.len() as u16;
            put16(&mut b, 0, map);
            b.extend_from_slice(&(page.len() as u16).to_le_bytes()); // cAlloc
            b.extend_from_slice(&0u16.to_le_bytes()); // cFree
            for o in offsets {
                b.extend_from_slice(&o.to_le_bytes());
            }
            data.push(b);
        }
        // HNHDR: signature, client, root, and four bits of fill level for each of the
        // first eight pages. The maps on page 8, 136, ... carry on from there.
        data[0][2] = 0xEC;
        data[0][3] = client;
        put32(&mut data[0], 4, root);
        for (i, f) in fill.iter().enumerate() {
            let (page, first, at) = match i {
                0..8 => (0, 0, 8),
                _ => {
                    let p = (i - 8) / 128 * 128 + 8;
                    (p, p, 2)
                }
            };
            data[page][at + (i - first) / 2] |= f << ((i - first) % 2 * 4);
        }
        let mut subs = self.subs;
        subs.sort_by_key(|(k, _)| *k);
        Loaded { data, subs }
    }
}

/// How much room is left in a heap page, in the sixteen steps MS-PST 2.3.1.2 counts in.
fn fill_level(free: usize) -> u8 {
    const AT_LEAST: [usize; 15] = [
        3584, 2560, 2048, 1792, 1536, 1280, 1024, 768, 512, 256, 128, 64, 32, 16, 8,
    ];
    AT_LEAST.iter().position(|&n| free >= n).unwrap_or(15) as u8
}

/// A property context, written from its records.
pub(crate) fn pc(props: &Props, subs: Vec<(u32, Loaded)>) -> Result<Loaded, String> {
    let mut h = Build::new(subs);
    let mut records = Vec::new();
    for (id, (ptype, v)) in props {
        let hnid = match v {
            Hnid::Inline(x) | Hnid::Sub(x) => *x,
            Hnid::Heap(b) => h.value(b)?,
        };
        records.push(
            [
                &id.to_le_bytes()[..],
                &ptype.to_le_bytes(),
                &hnid.to_le_bytes(),
            ]
            .concat(),
        );
    }
    let root = h.bth(2, 6, &records)?;
    Ok(h.finish(CLIENT_SIG_PC, root))
}

/// The columns SCANPST wants in every contents table and an OST's do not have: the
/// replication ids, 0x0E30 to 0x0E3D, in the order Outlook adds them. It named all five
/// for every folder in every log on issue #1. The template table in `dist-list.pst`,
/// which Outlook wrote, has them laid out just as [`add_columns`] does it.
pub(crate) const REPLICATION: [u32; 5] = [
    0x0E30_0102,
    0x0E33_0014,
    0x0E34_0102,
    0x0E3D_0102,
    0x0E3C_0102,
];

/// Give a table's header the columns it is missing. Returns how many bytes each row gains
/// and where, or nothing if the table is as it should be.
///
/// New cells go at the end of the 4-and-8-byte group, so the 2-byte, 1-byte and existence
/// groups behind it move along. No row has a value for any of them, and its existence
/// bits, which are new too, say so.
fn add_columns(info: &mut Vec<u8>) -> Option<(usize, usize)> {
    let mut cols: Vec<[u8; 8]> = info[22..22 + info[1] as usize * 8].as_chunks().0.to_vec();
    let at = u16le(info, 2) as usize;
    let missing: Vec<u32> = REPLICATION
        .into_iter()
        .filter(|t| cols.iter().all(|c| u32le(c, 0) != *t))
        .collect();
    let mut bit = cols.iter().map(|c| c[7] as usize + 1).max().unwrap_or(0);
    if missing.is_empty() || bit + missing.len() > 255 {
        return None;
    }
    let size = |t: u32| if t & 0xFFFF == 0x0014 { 8 } else { 4 };
    let gain: usize = missing.iter().map(|t| size(*t)).sum();
    for c in &mut cols {
        let ib = u16le(c, 4) as usize;
        if ib >= at {
            put16(c, 4, (ib + gain) as u16);
        }
    }
    let mut ib = at;
    for t in missing {
        let mut c = [0u8; 8];
        put32(&mut c, 0, t);
        put16(&mut c, 4, ib as u16);
        c[6] = size(t) as u8;
        c[7] = bit as u8;
        cols.push(c);
        ib += size(t);
        bit += 1;
    }
    cols.sort_by_key(|c| u32le(c, 0));
    // TCINFO: where each group ends, and last the row's width with its existence bits.
    let ceb = u16le(info, 6) as usize + gain;
    for group in [2, 4, 6] {
        let end = u16le(info, group) as usize + gain;
        put16(info, group, end as u16);
    }
    let width = (ceb + bit.div_ceil(8)).max(u16le(info, 8) as usize + gain);
    put16(info, 8, width as u16);
    info[1] = cols.len() as u8;
    info.truncate(22);
    info.extend(cols.concat());
    Some((at, gain))
}

/// A table's column tags, in the order they are stored.
#[cfg(test)]
pub(crate) fn columns(pst: &mut crate::ndb::Pst, n: &crate::ndb::Node) -> Vec<u32> {
    let heap = Heap::new(pst.node_blocks(n.bid_data).unwrap(), false).unwrap();
    let info = heap.item(heap.user_root).unwrap();
    let cols = info[22..].as_chunks::<8>().0;
    cols.iter().map(|c| u32le(c, 0)).collect()
}

/// A table context, taken apart and written again. MS-PST 2.3.4.
///
/// The rows keep their order, so the row index still sends each id to the right number
/// and its records go across as they are. What changes is every cell that names a value
/// by heap id. Returns the table, and how many cells named something that is not there.
fn table(
    heap: &Heap,
    mut subs: Vec<(u32, Loaded)>,
    contents: bool,
) -> Result<(Loaded, usize), String> {
    let mut info = heap.item(heap.user_root)?.to_vec();
    if info.len() < 22 || info.len() < 22 + info[1] as usize * 8 {
        return Err("its header is cut short".into());
    }
    let (ceb, width) = (u16le(&info, 6) as usize, u16le(&info, 8) as usize);
    let (index, rows) = (u32le(&info, 10), u32le(&info, 14));
    if ceb < 4 || ceb > width || u16le(&info, 2) as usize > ceb {
        return Err("its header does not describe a row".into());
    }
    let from = width;
    let gain = if contents {
        add_columns(&mut info)
    } else {
        None
    };
    let (ceb, width) = (u16le(&info, 6) as usize, u16le(&info, 8) as usize);
    if width > MAX_DATA {
        return Err("its rows are too wide for a block".into());
    }
    let out_of_row: Vec<(usize, usize)> = info[22..]
        .as_chunks::<8>()
        .0
        .iter()
        .take(info[1] as usize)
        .filter(|d| points_out(u16le(*d, 0)) && d[6] == 4)
        .map(|d| (u16le(d, 4) as usize, d[7] as usize))
        .filter(|(ib, bit)| ib + 4 <= ceb && ceb + bit / 8 < width)
        .collect();

    let in_sub = rows & 0x1F != 0;
    let blocks = if in_sub {
        let at = subs
            .iter()
            .position(|(k, _)| *k == rows)
            .ok_or_else(|| format!("its rows are in subnode 0x{rows:X}, which is not there"))?;
        subs.remove(at).1.data
    } else {
        vec![heap.item(rows)?.to_vec()]
    };

    let mut h = Build::new(subs);
    if in_sub {
        // Taken out of `subs` above, and going back in under the same id at the end.
        h.next_sub = h.next_sub.max((rows >> 5) + 1);
    }
    let root = h.alloc(&info)?;
    let new_index = if index == 0 {
        0
    } else {
        let (key, mut ent, mut records) = bth_at(heap, index)?;
        // An ANSI file numbers its rows in 2 bytes and a Unicode one in 4: TCROWID,
        // MS-PST 2.3.4.3.1.
        if ent == 2 {
            ent = 4;
            records.iter_mut().for_each(|r| r.extend([0, 0]));
        }
        h.bth(key, ent, &records)?
    };

    let mut lost = 0;
    let mut out = Vec::new();
    // Whole rows a block, and whatever is left at the end of one is padding.
    for r in blocks.iter().flat_map(|b| b.chunks_exact(from)) {
        let mut r = r.to_vec();
        if let Some((at, n)) = gain {
            r.splice(at..at, std::iter::repeat_n(0, n));
            r.resize(width, 0);
        }
        for &(ib, bit) in &out_of_row {
            let v = u32le(&r, ib);
            let set = r[ceb + bit / 8] & (0x80 >> (bit % 8)) != 0;
            if v & 0x1F != 0 && set {
                continue; // a subnode, which keeps its id
            }
            let new = match heap.item(if set { v } else { 0 }) {
                Ok(b) => h.value(b)?,
                Err(_) => {
                    lost += 1;
                    0
                }
            };
            put32(&mut r, ib, new);
        }
        out.push(r);
    }

    let new_rows = if out.is_empty() {
        0
    } else if !in_sub && out.len() * width <= MAX_ALLOC {
        h.alloc(&out.concat())?
    } else {
        let mut data: Vec<Vec<u8>> = out.chunks(MAX_DATA / width).map(|c| c.concat()).collect();
        let last = data.len() - 1;
        for b in &mut data[..last] {
            b.resize(MAX_DATA, 0);
        }
        if in_sub {
            let subs = Vec::new();
            h.subs.push((rows, Loaded { data, subs }));
            rows
        } else {
            h.sub(data)?
        }
    };
    put32(&mut info, 10, new_index);
    put32(&mut info, 14, new_rows);
    put32(&mut info, 18, 0); // hidIndex, which MS-PST calls deprecated
    *h.at(root) = info;
    Ok((h.finish(CLIENT_SIG_TC, root), lost))
}

/// Whether a heap or a table's rows can go across as they are. More than one block never
/// can: an OST's heap ids name the second one differently.
fn fits(data: &[Vec<u8>]) -> bool {
    data.len() <= 1 && data.iter().all(|b| b.len() <= MAX_DATA)
}

/// Make a node read out of an OST or an ANSI PST into one a Unicode PST can hold, and
/// everything under it. `wide` says its heap ids are the 4K-page OST's; see [`Heap`].
/// `contents` says it is a folder's contents table, which needs [`REPLICATION`].
pub(crate) fn fit(
    l: Loaded,
    wide: bool,
    contents: bool,
    what: &str,
    problems: &mut Vec<String>,
) -> Loaded {
    let mut l = l;
    // Set for a table whose rows are already in place, so they are not packed as a stream.
    let mut done = None;
    let head = l.data.first().map_or(&[][..], |b| &b[..b.len().min(18)]);
    if head.len() >= 12 && head[2] == 0xEC {
        let client = head[3];
        let rebuilt = Heap::new(l.data.clone(), wide).and_then(|heap| {
            let info = heap
                .item(heap.user_root)
                .ok()
                .filter(|i| client == CLIENT_SIG_TC && i.len() >= 22);
            let rows = info.map(|i| u32le(i, 14));
            let lacks = contents
                && info.is_some_and(|i| {
                    let cols = i[22..].as_chunks::<8>().0;
                    REPLICATION
                        .iter()
                        .any(|t| cols.iter().all(|c| u32le(c, 0) != *t))
                });
            let row_blocks = l.subs.iter().find(|(k, _)| Some(*k) == rows);
            let narrow = info
                .and_then(|i| heap.item(u32le(i, 10)).ok())
                .is_some_and(|b| b.len() == 8 && b[2] == 2);
            if !lacks && !narrow && fits(&l.data) && row_blocks.is_none_or(|(_, s)| fits(&s.data)) {
                return Ok(None);
            }
            match client {
                CLIENT_SIG_PC => pc(&raw_props(&heap)?, l.subs.clone()).map(|t| Some((t, 0))),
                CLIENT_SIG_TC => table(&heap, l.subs.clone(), contents).map(Some),
                c => Err(format!(
                    "it holds client type 0x{c:02X}, which has no layout here"
                )),
            }
        });
        match rebuilt {
            Ok(None) => {}
            Ok(Some((t, lost))) => {
                if lost > 0 {
                    problems.push(format!(
                        "{what}: {lost} cell(s) in this table named a value that is not in the \
                         file, and are now empty."
                    ));
                }
                if client == CLIENT_SIG_TC {
                    let i = Heap::new(t.data.clone(), false)
                        .and_then(|h| h.item(h.user_root).map(|i| u32le(i, 14)));
                    done = i.ok();
                }
                l = t;
            }
            Err(e) if fits(&l.data) => problems.push(format!(
                "{what}: this table's rows could not be laid out again for a PST: {e}"
            )),
            Err(e) => {
                problems.push(format!(
                    "{what}: a heap too big for a PST's 8176-byte blocks could not be rebuilt \
                     ({e}), so it was cut to fit. Anything stored in it may read back wrong."
                ));
                l.data = stream(l.data);
            }
        }
    } else {
        l.data = stream(l.data);
    }
    l.subs = l
        .subs
        .into_iter()
        .map(|(k, s)| {
            if Some(k) == done {
                return (k, s);
            }
            let s = fit(
                s,
                wide,
                false,
                &format!("{what}, subnode 0x{k:X}"),
                problems,
            );
            (k, s)
        })
        .collect();
    l
}

/// Bytes addressed by offset across the whole stream, not by block. Left alone if every
/// block fits; otherwise laid out as full blocks and one short one.
fn stream(data: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if data.iter().all(|b| b.len() <= MAX_DATA) {
        return data;
    }
    let all = data.concat();
    all.chunks(MAX_DATA).map(<[u8]>::to_vec).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The rebuild itself is driven end to end, from a real OST's format, by
    // `tests/big_heaps.rs`.
    #[test]
    fn fill_levels_follow_the_spec_table() {
        assert_eq!(fill_level(8000), 0);
        assert_eq!(fill_level(3583), 1);
        assert_eq!(fill_level(8), 14);
        assert_eq!(fill_level(7), 15);
    }
}
