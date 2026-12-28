//! A folder too big for one heap page, out of an OST and into a PST.
//!
//! Issues #1 and #3: an Outlook 2013 OST keeps heaps in 64KB pages, a PST in 8KB ones, and
//! cutting one into the other left SCANPST with `bad ibHnpm` and a fatal 80040900. The
//! mailboxes that showed it are private and no public fixture has a folder this big, so
//! this grafts one onto the real OST: a contents table of 3,000 rows, and a message whose
//! properties fill three heap pages. The graft is written here from the format, sharing no
//! code with the converter, and `PSTFREE_KEEP=<dir>` leaves both files behind so libpff
//! can be asked about them too.

use pstfree::ltp::{read_node_pc, read_tc, Value};
use pstfree::ndb::{crc32, Crypt, Node, Pst};
use std::collections::BTreeMap;

const SRC: &str = "tests/data/example-2013.ost";
const PAGE: usize = 4096;
const BLOCK: usize = 65512;
const PST_BLOCK: usize = 8176;
const ROWS: u32 = 3000;
const ROW: usize = 24;
const ROWS_NID: u32 = 0x3F;

fn le(b: &[u8], at: usize, n: usize) -> usize {
    b[at..at + n]
        .iter()
        .rev()
        .fold(0, |a, x| a << 8 | *x as usize)
}
fn put(b: &mut [u8], at: usize, v: u64, n: usize) {
    b[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
}
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// A heap in the 4K-page format: pages of up to 65512 bytes, ids with 14 bits of index.
struct WideHeap(Vec<Vec<Vec<u8>>>);

impl WideHeap {
    fn alloc(&mut self, b: Vec<u8>) -> u32 {
        let page = self.0.last().unwrap();
        let used: usize = page.iter().map(|a| a.len() + 2).sum();
        if used + b.len() + 32 > BLOCK {
            self.0.push(Vec::new());
        }
        let at = self.0.len() - 1;
        self.0[at].push(b);
        (at as u32) << 19 | (self.0[at].len() as u32) << 5
    }

    fn blocks(&self, client: u8, root: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (i, page) in self.0.iter().enumerate() {
            let mut b = vec![0u8; if i == 0 { 12 } else { 2 }];
            let mut offs = vec![b.len()];
            for a in page {
                b.extend(a);
                offs.push(b.len());
            }
            let map_len = 4 + 2 * offs.len();
            let map = if i + 1 == self.0.len() {
                b.len().next_multiple_of(2)
            } else {
                BLOCK - map_len
            };
            b.resize(map + map_len, 0);
            put(&mut b, 0, map as u64, 2);
            put(&mut b, map, page.len() as u64, 2);
            for (k, o) in offs.iter().enumerate() {
                put(&mut b, map + 4 + 2 * k, *o as u64, 2);
            }
            out.push(b);
        }
        out[0][2] = 0xEC;
        out[0][3] = client;
        put(&mut out[0], 4, root as u64, 4);
        out
    }

    /// A B-tree of one level over leaves of 500 records.
    fn bth(&mut self, key: usize, records: &[Vec<u8>]) -> u32 {
        let mut above = Vec::new();
        for leaf in records.chunks(500) {
            let hid = self.alloc(leaf.concat());
            above.extend([&leaf[0][..key], &hid.to_le_bytes()].concat());
        }
        let root = self.alloc(above);
        let ent = records[0].len() - key;
        self.alloc([&[0xB5, key as u8, ent as u8, 1][..], &root.to_le_bytes()].concat())
    }
}

/// The OST with things added to the end of it, and an index over all of it.
struct Graft {
    buf: Vec<u8>,
    encode: Option<[u8; 256]>,
    bbt: BTreeMap<u64, Vec<u8>>,
    nbt: BTreeMap<u64, Vec<u8>>,
    next: u64,
}

impl Graft {
    fn open(crypt: Crypt) -> Graft {
        let buf = std::fs::read(SRC).unwrap();
        let encode = (crypt == Crypt::Permute).then(|| {
            let mut plain: Vec<u8> = (0..=255).collect();
            pstfree::crypt::permute_decode(&mut plain);
            let mut t = [0u8; 256];
            for (coded, p) in plain.iter().enumerate() {
                t[*p as usize] = coded as u8;
            }
            t
        });
        let mut g = Graft {
            buf,
            encode,
            bbt: BTreeMap::new(),
            nbt: BTreeMap::new(),
            next: 1 << 24,
        };
        for (root, bbt) in [(224, false), (240, true)] {
            let mut stack = vec![le(&g.buf, root, 8)];
            while let Some(at) = stack.pop() {
                let p = g.buf[at..at + PAGE].to_vec();
                let (n, size, level) = (le(&p, 4056, 2), p[4060] as usize, p[4061]);
                for e in p.chunks_exact(size).take(n) {
                    match (level, bbt) {
                        (0, true) => g.bbt.insert(le(e, 0, 8) as u64 & !1, e.to_vec()),
                        (0, false) => g.nbt.insert(le(e, 0, 8) as u64, e.to_vec()),
                        _ => {
                            stack.push(le(e, 16, 8));
                            None
                        }
                    };
                }
            }
        }
        g
    }

    fn block(&mut self, data: &[u8], internal: bool) -> u64 {
        self.next += 4;
        let bid = self.next | if internal { 2 } else { 0 };
        let mut data = data.to_vec();
        if let (Some(t), false) = (&self.encode, internal) {
            data.iter_mut().for_each(|b| *b = t[*b as usize]);
        }
        let at = self.buf.len().next_multiple_of(512);
        let span = (data.len() + 24).next_multiple_of(512);
        self.buf.resize(at + span, 0);
        self.buf[at..at + data.len()].copy_from_slice(&data);
        let t = at + span - 24;
        let x = at as u32 ^ bid as u32;
        put(&mut self.buf, t, data.len() as u64, 2);
        put(&mut self.buf, t + 2, ((x >> 16) ^ (x & 0xFFFF)) as u64, 2);
        put(&mut self.buf, t + 4, crc32(&data) as u64, 4);
        put(&mut self.buf, t + 8, bid, 8);
        put(&mut self.buf, t + 18, data.len() as u64, 2); // not compressed
        let mut e = vec![0u8; 24];
        put(&mut e, 0, bid, 8);
        put(&mut e, 8, at as u64, 8);
        put(&mut e, 16, data.len() as u64, 2);
        put(&mut e, 18, data.len() as u64, 2);
        put(&mut e, 20, 2, 2);
        self.bbt.insert(bid, e);
        bid
    }

    fn stream(&mut self, blocks: &[Vec<u8>]) -> u64 {
        let mut x = vec![1, 1, 0, 0, 0, 0, 0, 0];
        put(&mut x, 2, blocks.len() as u64, 2);
        put(
            &mut x,
            4,
            blocks.iter().map(Vec::len).sum::<usize>() as u64,
            4,
        );
        for b in blocks {
            x.extend(self.block(b, false).to_le_bytes());
        }
        self.block(&x, true)
    }

    fn node(&mut self, nid: u32, data: u64, sub: u64, parent: u32) {
        let mut e = vec![0u8; 32];
        put(&mut e, 0, nid as u64, 8);
        put(&mut e, 8, data, 8);
        put(&mut e, 16, sub, 8);
        put(&mut e, 24, parent as u64, 4);
        self.nbt.insert(nid as u64, e);
    }

    fn page(&mut self, ptype: u8, level: u8, entries: &[Vec<u8>]) -> (u64, u64) {
        self.next += 4;
        let bid = self.next;
        let size = entries[0].len();
        let mut p = entries.concat();
        p.resize(PAGE, 0);
        put(&mut p, 4056, entries.len() as u64, 2);
        put(&mut p, 4058, (4056 / size) as u64, 2);
        p[4060] = size as u8;
        p[4061] = level;
        p[4072] = ptype;
        p[4073] = ptype;
        let at = self.buf.len().next_multiple_of(PAGE);
        let x = at as u32 ^ bid as u32;
        put(&mut p, 4074, ((x >> 16) ^ (x & 0xFFFF)) as u64, 2);
        let sum = crc32(&p[..4072]);
        put(&mut p, 4076, sum as u64, 4);
        put(&mut p, 4080, bid, 8);
        self.buf.resize(at, 0);
        self.buf.extend(p);
        (bid, at as u64)
    }

    fn tree(&mut self, ptype: u8, leaves: Vec<Vec<u8>>, at: usize) {
        let (mut entries, mut level) = (leaves, 0);
        loop {
            let mut above = Vec::new();
            for group in entries.chunks(4056 / entries[0].len()) {
                let (bid, ib) = self.page(ptype, level, group);
                above.push([&group[0][..8], &bid.to_le_bytes(), &ib.to_le_bytes()].concat());
            }
            if above.len() == 1 {
                self.buf[at..at + 16].copy_from_slice(&above[0][8..]);
                return;
            }
            (entries, level) = (above, level + 1);
        }
    }

    fn finish(mut self, path: &str) {
        self.tree(0x81, self.nbt.values().cloned().collect(), 216);
        self.tree(0x80, self.bbt.values().cloned().collect(), 232);
        let len = self.buf.len() as u64;
        put(&mut self.buf, 184, len, 8);
        let sum = crc32(&self.buf[8..479]) as u64;
        put(&mut self.buf, 4, sum, 4);
        let sum = crc32(&self.buf[8..524]) as u64;
        put(&mut self.buf, 524, sum, 4);
        std::fs::write(path, self.buf).unwrap();
    }
}

fn row_id(i: u32) -> u32 {
    (0x20000 + i) << 5 | 4
}
/// Row 7's subject is too long for a PST's heap, which must move it to a subnode.
fn subject(i: u32) -> String {
    format!("subject {i} ").repeat(if i == 7 { 300 } else { 1 })
}

/// The OST with a 3,000-message folder and a three-page message in it.
fn grafted(path: &str) -> (Node, Node) {
    let mut pst = Pst::open(SRC).unwrap();
    let nodes = pst.nodes();
    let message = *nodes.iter().find(|n| n.nid_type() == 4).unwrap();
    // An empty folder's contents table, which gets the big one in its place.
    let contents = *nodes
        .iter()
        .find(|n| {
            n.nid_type() == 0x0E
                && nodes.iter().any(|f| f.nid == n.nid & !0x1F | 2)
                && read_tc(&mut pst, n.bid_data, n.bid_sub).is_ok_and(|t| t.rows.is_empty())
        })
        .expect("an empty folder");
    let mut g = Graft::open(pst.crypt);

    let mut h = WideHeap(vec![vec![]]);
    let mut rows = Vec::new();
    for i in 0..ROWS {
        let mut r = vec![0u8; ROW];
        put(&mut r, 0, row_id(i) as u64, 4);
        put(&mut r, 4, i as u64, 4);
        put(&mut r, 8, h.alloc(utf16(&subject(i))) as u64, 4);
        put(&mut r, 12, i as u64 * 3, 4);
        r[20] = 0b1111_0000;
        rows.push(r);
    }
    let index: Vec<Vec<u8>> = (0..ROWS)
        .map(|i| [row_id(i).to_le_bytes(), i.to_le_bytes()].concat())
        .collect();
    let index = h.bth(4, &index);
    let mut info = vec![0x7C, 4];
    for v in [20u16, 20, 20, ROW as u16] {
        info.extend(v.to_le_bytes());
    }
    for v in [index, ROWS_NID, 0] {
        info.extend(v.to_le_bytes());
    }
    // Columns in tag order: subject, size, row id, row version.
    for (tag, ib, bit) in [
        (0x0037_001Fu32, 8u8, 2u8),
        (0x0E08_0003, 12, 3),
        (0x67F2_0003, 0, 0),
        (0x67F3_0003, 4, 1),
    ] {
        info.extend(tag.to_le_bytes());
        info.extend([ib, 0, 4, bit]);
    }
    let root = h.alloc(info);
    assert!(
        h.0.len() > 1 && h.0[0].len() > 2047,
        "should need every bit of a wide id"
    );
    let data = g.stream(&h.blocks(0x7C, root));

    // Whole rows a block, each but the last padded out: 65512 is not a multiple of 24.
    let mut blocks: Vec<Vec<u8>> = rows.chunks(BLOCK / ROW).map(|c| c.concat()).collect();
    blocks[0].resize(BLOCK, 0);
    let bid = g.stream(&blocks);
    let mut sl = vec![2, 0, 1, 0, 0, 0, 0, 0];
    sl.extend((ROWS_NID as u64).to_le_bytes());
    sl.extend(bid.to_le_bytes());
    sl.extend(0u64.to_le_bytes());
    let sub = g.block(&sl, true);
    g.node(contents.nid, data, sub, contents.nid_parent);

    // The messages the rows name: all the same one, but for the first.
    let folder = contents.nid & !0x1F | 2;
    for i in 1..ROWS {
        g.node(row_id(i), message.bid_data, message.bid_sub, folder);
    }
    let mut h = WideHeap(vec![vec![]]);
    let mut props = vec![(0x001Au16, h.alloc(utf16("IPM.Note")))];
    for i in 0..300u16 {
        props.push((
            0x6800 + i,
            h.alloc(utf16(&format!("value {i} ").repeat(40))),
        ));
    }
    props.push((0x6A00, h.alloc(utf16(&"long ".repeat(1000)))));
    let records: Vec<Vec<u8>> = props
        .iter()
        .map(|(id, hid)| [&id.to_le_bytes()[..], &[0x1F, 0], &hid.to_le_bytes()].concat())
        .collect();
    let root = h.bth(2, &records);
    assert!(h.0.len() > 2);
    let data = g.stream(&h.blocks(0xBC, root));
    g.node(row_id(0), data, 0, folder);
    g.finish(path);
    (
        contents,
        Node {
            nid: row_id(0),
            bid_data: data,
            bid_sub: 0,
            nid_parent: folder,
        },
    )
}

/// What SCANPST checks of a heap, by the messages it printed when these were broken.
fn scanpst(blocks: &[Vec<u8>], what: &str) {
    for (i, b) in blocks.iter().enumerate() {
        assert!(b.len() <= PST_BLOCK, "{what}: block too big");
        if i + 1 < blocks.len() {
            assert_eq!(b.len(), PST_BLOCK, "{what}: middle page not full");
        }
        let map = le(b, 0, 2);
        assert!(map + 4 <= b.len(), "{what}: bad ibHnpm {map} in block {i}");
        let (count, free) = (le(b, map, 2), le(b, map + 2, 2));
        assert_eq!(
            map + 4 + 2 * (count + 1),
            b.len(),
            "{what}: cAlloc and the page disagree"
        );
        assert!(
            count <= 2047 && free <= count,
            "{what}: cAlloc {count}, cFree {free}"
        );
        let head = match i {
            0 => 12,
            i if i >= 8 && (i - 8) % 128 == 0 => 66,
            _ => 2,
        };
        assert_eq!(
            le(b, map + 4, 2),
            head,
            "{what}: first alloc doesn't point to end of header"
        );
        let offs: Vec<usize> = (0..=count).map(|k| le(b, map + 4 + 2 * k, 2)).collect();
        assert!(
            offs.windows(2).all(|w| w[0] < w[1] && w[1] - w[0] <= 3580),
            "{what}: {offs:?}"
        );
        assert!(
            offs[count] <= map,
            "{what}: the last allocation runs into the map"
        );
    }
}

fn text(v: Option<&Value>) -> &str {
    match v {
        Some(Value::Str(s)) => s,
        other => panic!("{other:?} is not a string"),
    }
}

fn check(pst: &mut Pst, contents: u32, message: u32) {
    let nodes = pst.nodes();
    let find = |nid: u32| *nodes.iter().find(|n| n.nid == nid).unwrap();
    let n = find(contents);
    let tc = read_tc(pst, n.bid_data, n.bid_sub).expect("the table should read");
    assert_eq!(tc.rows.len(), ROWS as usize);
    for (r, i) in tc.rows.iter().zip(0..) {
        assert_eq!(r.id, row_id(i));
        assert_eq!(r.int(0x0E08), Some(i as i64 * 3), "row {i}");
        assert_eq!(r.str(0x0037), Some(&subject(i)[..]), "row {i}");
    }
    let pc = read_node_pc(pst, &find(message)).expect("the message should read");
    assert_eq!(pc.props.len(), 302);
    for i in 0..300u16 {
        assert_eq!(
            text(pc.props.get(&(0x6800 + i))),
            format!("value {i} ").repeat(40)
        );
    }
    assert_eq!(text(pc.props.get(&0x6A00)), "long ".repeat(1000));
}

#[test]
fn a_big_ost_folder_becomes_heaps_a_pst_can_hold() {
    if !std::path::Path::new(SRC).exists() {
        eprintln!("skipping: run tests/fetch-fixtures.ps1");
        return;
    }
    let keep = std::env::var("PSTFREE_KEEP").ok();
    let dir = keep
        .as_ref()
        .map_or(std::env::temp_dir().join("pstfree-big-heaps"), Into::into);
    std::fs::create_dir_all(&dir).unwrap();
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let (src, out) = (path("big.ost"), path("big.pst"));
    let (contents, message) = grafted(&src);

    let mut ost = Pst::open(&src).unwrap();
    check(&mut ost, contents.nid, message.nid);
    let nodes = ost.nodes();
    assert!(ost.warnings.is_empty(), "{:?}", ost.warnings);

    let r = pstfree::convert::convert(&mut ost, &nodes, &out, &mut |_, _| {}).unwrap();
    assert!(r.problems.is_empty(), "{:?}", r.problems);
    let mut pst = Pst::open(&out).unwrap();
    check(&mut pst, contents.nid, message.nid);

    // Every heap in the file, and every stream's blocks, by SCANPST's rules.
    let mut heaps = 0;
    for n in pst.nodes() {
        let blocks = pst.node_blocks(n.bid_data).unwrap();
        if n.nid == contents.nid || n.nid == message.nid {
            assert!(
                blocks.len() > 9,
                "should reach the page with a fill-level map"
            );
            scanpst(&blocks, &format!("node 0x{:X}", n.nid));
            heaps += 1;
        }
        for (k, s) in pst.subnodes(n.bid_sub).unwrap() {
            let b = pst.node_blocks(s.data).unwrap();
            let full = b.iter().rev().skip(1).all(|b| b.len() == PST_BLOCK);
            assert!(
                full,
                "node 0x{:X}, subnode 0x{k:X}: middle page not full",
                n.nid
            );
        }
    }
    assert_eq!(heaps, 2);

    // The row index has to find each row: records in order, over 3,000 of them.
    let n = *pst.nodes().iter().find(|n| n.nid == contents.nid).unwrap();
    let blocks = pst.node_blocks(n.bid_data).unwrap();
    let item = |hid: usize| {
        let (b, i) = (&blocks[hid >> 16], (hid >> 5 & 0x7FF) - 1);
        let map = le(b, 0, 2) + 4 + 2 * i;
        &b[le(b, map, 2)..le(b, map + 2, 2)]
    };
    let header = item(le(item(le(&blocks[0], 4, 4)), 10, 4));
    let (mut level, mut hids) = (header[3], vec![le(header, 4, 4)]);
    while level > 0 {
        hids = hids
            .iter()
            .flat_map(|h| item(*h).chunks(8).map(|e| le(e, 4, 4)))
            .collect();
        level -= 1;
    }
    let found: Vec<(u32, u32)> = hids
        .iter()
        .flat_map(|h| {
            item(*h)
                .chunks(8)
                .map(|e| (le(e, 0, 4) as u32, le(e, 4, 4) as u32))
        })
        .collect();
    assert_eq!(found, (0..ROWS).map(|i| (row_id(i), i)).collect::<Vec<_>>());

    // And a split of the same OST, which cuts that table down part by part and then reads
    // every part back against the source.
    let parts = dir.join("parts");
    let _ = std::fs::remove_dir_all(&parts);
    let plan = pstfree::split::Plan {
        max_bytes: Some(16 << 20),
        by: None,
    };
    let r = pstfree::split::split(
        &mut ost,
        &nodes,
        &src,
        parts.to_str().unwrap(),
        &plan,
        &mut |_| {},
    )
    .expect("the split should check out");
    assert!(
        r.parts.len() > 1 && r.problems.is_empty(),
        "{} parts, {:?}",
        r.parts.len(),
        r.problems
    );
    for p in &r.parts {
        assert!(p.bytes <= 16 << 20, "{} is {} bytes", p.path, p.bytes);
        let mut pst = Pst::open(&p.path).unwrap();
        let n = *pst.nodes().iter().find(|n| n.nid == contents.nid).unwrap();
        for b in pst.node_blocks(n.bid_data).unwrap().iter().rev().skip(1) {
            assert_eq!(b.len(), PST_BLOCK, "{}: middle page not full", p.path);
        }
    }
    if keep.is_none() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
