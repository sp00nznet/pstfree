//! Turn a file a PST cannot hold into one: an Outlook 2013+ OST, or an ANSI PST.
//!
//! This is the third thing the payware sells — "OST to PST Converter" — and the one
//! [`repair`](crate::repair) refused, correctly, because it is not a repair. A repair
//! copies blocks byte for byte and rebuilds only the index around them, which is why it
//! cannot corrupt a property. A conversion cannot do that: the 4K-page format an Outlook
//! 2013 OST uses stores its blocks compressed, up to 64KB each, and a PST's blocks are
//! plain and hold 8176 bytes at the very most. Every block has to be decoded, and some of
//! them have to be taken apart.
//!
//! An ANSI PST — Outlook 97 to 2002 — arrives here for a different reason and leaves by
//! the same door. Nothing in it is compressed and its blocks are already small enough,
//! but every id and offset in it is 32 bits and both its trailers are a different shape,
//! so a block copied across would carry a trailer no Unicode reader can parse. Rebuilding
//! a level up sidesteps all of that: the *contents* of a stream are the same bytes in
//! both formats, and it is only the plumbing around them that has to be rewritten. The
//! same pass also lifts the 2GB ceiling the ANSI format is stuck behind, which is the
//! other half of why anyone wants this conversion.
//!
//! So this rebuilds the file a level up. It walks the nodes, and for each one takes the
//! *data stream* behind it — whatever chain of blocks and XBLOCKs the OST used to hold it
//! — and lays that stream out again as a PST would: plain blocks, an XBLOCK over them
//! when there is more than one, an XXBLOCK when there are more than fit in an XBLOCK.
//! Subnode trees are rebuilt the same way, recursively, since an attachment is a subnode
//! and an embedded message is a subnode tree hanging off one.
//!
//! **Block boundaries are kept where they exist.** That is not tidiness. A heap-on-node —
//! which is how every property context and every table is stored — addresses its
//! allocations by *which block* they are in (MS-PST 2.3.1.1, the `hidBlockIndex` field of
//! an HID). Re-splitting a stream at different offsets would leave every one of those
//! pointing at the wrong place, and the file would parse and give back the wrong answers,
//! which is worse than failing. So a heap that fits is not touched, bar a table a PST needs more of (see [`crate::repage`]), and one that does not is taken
//! apart and rebuilt by [`crate::repage`], which knows where every reference in it is. An
//! OST's heap pages run to 64KB, so any folder with a few thousand messages has one.
//!
//! Nothing is re-encoded: the output declares `NDB_CRYPT_NONE` and its blocks are written
//! plain. The encoding is keyless and protects nothing — that is the whole argument of
//! this project — so preserving it would be work in exchange for nothing.

use crate::ltp::{read_node_pc, Heap, NID_ROOT_FOLDER};
use crate::maps::Laid;
use crate::ndb::{crc32, u16le, u64le, Node, Pst};
use crate::repage::{fit, pc, raw_props, Hnid, Props};
use crate::repair::{
    block_span, build_tree, pad, place_aligned, put16, put32, put64, sig, Rebuilt, AMAP_FIRST,
    BBTENTRY, BLOCK_ALIGN, ESSENTIAL, MAP_SLOTS, NBTENTRY, PAGE, PTYPE_BBT, PTYPE_NBT,
};
use std::io::Write;

/// The most a PST data block can hold: 8KB all in, less the 16-byte trailer.
/// MS-PST 2.2.2.8.
pub(crate) const MAX_DATA: usize = 8176;
/// An XBLOCK is a header and then 8 bytes an entry, in one block.
const X_ENTRIES: usize = (MAX_DATA - 8) / 8;
/// An SLBLOCK entry is a local id and two block ids, padded to 24.
const SL_ENTRIES: usize = (MAX_DATA - 8) / 24;
/// An SIBLOCK entry is a local id and the block below it.
const SI_ENTRIES: usize = (MAX_DATA - 8) / 16;

/// The PST client signature, 'SM'. An OST says 'SO' and is otherwise the same header.
const MAGIC_PST: u16 = 0x4D53;
/// `wVer` for the 512-byte-page Unicode format, and `wVerClient` to go with it. An
/// Outlook 2013 OST carries 36 and 12; both fixtures agree on what a PST carries.
const VER_UNICODE: u16 = 23;
const VER_CLIENT: u16 = 19;

/// How deep a subnode tree may nest before this gives up. An attachment is a subnode, an
/// embedded message is a subnode tree under one, and its attachments are subnodes of
/// that — real files go two or three deep. A hundred is a damaged file pointing at
/// itself, and the recursion here is the thing that would notice by overflowing a stack.
const MAX_NEST: u32 = 100;

/// A block id's low bits: bit 1 says the block is an index or a subnode tree rather than
/// data, which is what tells a reader not to try to decode it. MS-PST 2.2.2.2.
const BID_INTERNAL: u64 = 2;

/// The file being written, and the index of it built up as it goes.
///
/// Everything is written in one forward pass, so this never holds more than a single data
/// stream at a time. The header is the one thing written twice: a placeholder first,
/// because the B-tree roots it names do not exist until the end, and the real one after a
/// seek back to nought.
///
/// Shared with [`crate::split`], which writes several files this way and needs to know,
/// before it writes a message, exactly where that message would end. That is what `dry`
/// is for: the same code runs, every id and offset is worked out the same way, and
/// nothing reaches the disk. One code path for both means the measurement cannot drift
/// from what is actually written.
pub(crate) struct Out {
    f: std::io::BufWriter<std::fs::File>,
    name: String,
    /// Where the next block goes, before alignment and the map slots are accounted for.
    pub(crate) pos: u64,
    /// BBTENTRY leaves, in the order the blocks were written, which is bid order.
    pub(crate) bbt: Vec<(u64, Vec<u8>)>,
    /// The counter behind every id handed out. A BID's low two bits are flags, so the
    /// counter is the id shifted down by two, exactly as `bidNextB` in the header is.
    next: u64,
    pub(crate) problems: Vec<String>,
    /// Work everything out and write nothing. See [`Out::measure`].
    dry: bool,
}

/// A node's data stream and subnode tree, read out of the source and held in memory.
///
/// One node at a time — a message with its attachments — so this is as big as the
/// biggest message, not the file. Holding it rather than streaming it is what lets a
/// split measure a message exactly and then write it without reading it twice.
#[derive(Clone)]
pub(crate) struct Loaded {
    /// The data stream, as the blocks it was stored in. See the note at the top of this
    /// module about why the boundaries are kept.
    pub(crate) data: Vec<Vec<u8>>,
    /// Every subnode, by local id, in id order, each with its own tree below it.
    pub(crate) subs: Vec<(u32, Loaded)>,
}

/// Read a node and everything under it, laid out the way a Unicode PST would hold it.
///
/// A Unicode PST's own nodes come back exactly as they are. An OST's or an ANSI PST's are
/// put through [`fit`], which leaves alone whatever already fits.
pub(crate) fn load(pst: &mut Pst, n: &Node, problems: &mut Vec<String>) -> Result<Loaded, String> {
    let l = load_raw(pst, n.bid_data, n.bid_sub, n.nid, 0)?;
    if pst.is_small_page() {
        return Ok(l);
    }
    let what = format!("node 0x{:X}", n.nid);
    let contents = n.nid_type() == NID_TYPE_CONTENTS;
    Ok(fit(l, pst.wide_heaps(), contents, &what, problems))
}

fn load_raw(pst: &mut Pst, data: u64, sub: u64, nid: u32, depth: u32) -> Result<Loaded, String> {
    if depth > MAX_NEST {
        return Err(format!(
            "subnode trees nest more than {MAX_NEST} deep under node 0x{nid:X} — \
             the file points at itself"
        ));
    }
    let data = if data == 0 {
        Vec::new()
    } else {
        pst.node_blocks(data)?
    };
    // `subnodes` hands back the leaves with any SIBLOCK level above them already
    // flattened away, so what comes back is the whole set and the shape is this code's
    // to choose again.
    let mut list: Vec<(u32, crate::ndb::Sub)> = pst.subnodes(sub)?.into_iter().collect();
    list.sort_by_key(|(k, _)| *k);
    let mut subs = Vec::with_capacity(list.len());
    for (sub_nid, s) in list {
        subs.push((sub_nid, load_raw(pst, s.data, s.sub, nid, depth + 1)?));
    }
    Ok(Loaded { data, subs })
}

impl Out {
    fn new(path: &str, first_bid_index: u64) -> Result<Out, String> {
        let f = std::fs::File::create(path).map_err(|e| format!("{path}: {e}"))?;
        Out::start(f, path, first_bid_index)
    }

    /// The same, but refusing to touch a file that already exists — under any name,
    /// including one that turns out to be the source by another route. A split writes
    /// many files into a folder somebody chose, and none of them may replace anything.
    pub(crate) fn create_new(path: &str, first_bid_index: u64) -> Result<Out, String> {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("{path}: {e}"))?;
        Out::start(f, path, first_bid_index)
    }

    fn start(f: std::fs::File, path: &str, first_bid_index: u64) -> Result<Out, String> {
        let mut o = Out {
            f: std::io::BufWriter::with_capacity(1 << 20, f),
            name: path.to_string(),
            pos: 0,
            bbt: Vec::new(),
            next: first_bid_index,
            problems: Vec::new(),
            dry: false,
        };
        // Zeroes over the header and the first section's map slots, so the file actually
        // contains them: the real header is written back over these at the end, once the
        // B-tree roots it has to name exist. Skipping the space rather than writing it
        // would leave the front of the file missing, which is the sort of thing that
        // still reads correctly by sweeping and is wrong all the same.
        let start = AMAP_FIRST + MAP_SLOTS * PAGE;
        pad(&mut o.f, &mut o.pos, start).map_err(|e| format!("{path}: {e}"))?;
        Ok(o)
    }

    /// Where this file would end, and how many blocks it would have gained, if `nodes`
    /// were written next — without writing them.
    ///
    /// Runs the real writer with output switched off and then winds every counter back,
    /// so the answer is exact — alignment, map slots, XBLOCKs and all — rather than an
    /// estimate that could disagree with the file by a block at the worst moment.
    pub(crate) fn measure(&mut self, nodes: &[&Loaded]) -> Result<(u64, u64), String> {
        let (pos, next, problems) = (self.pos, self.next, self.problems.len());
        self.dry = true;
        let mut r = Ok((0, 0));
        for node in nodes {
            r = self.put(node);
            if r.is_err() {
                break;
            }
        }
        self.dry = false;
        let (end, blocks) = (self.pos, self.next - next);
        self.pos = pos;
        self.next = next;
        self.problems.truncate(problems);
        r.map(|_| (end, blocks))
    }

    /// Write a loaded node: its data stream, then its subnode tree. Returns the two ids
    /// its NBTENTRY names.
    pub(crate) fn put(&mut self, node: &Loaded) -> Result<(u64, u64), String> {
        let data = self.put_stream(&node.data)?;
        let sub = self.put_subtree(&node.subs)?;
        Ok((data, sub))
    }

    fn io(&self, e: std::io::Error) -> String {
        format!("{}: {e}", self.name)
    }

    fn take_bid(&mut self, internal: bool) -> u64 {
        let bid = (self.next << 2) | if internal { BID_INTERNAL } else { 0 };
        self.next += 1;
        bid
    }

    /// Write one block and return the id it was given.
    ///
    /// Every block in the output goes through here, which is why there is exactly one
    /// place that knows a trailer's shape, and one place that knows a block may not sit
    /// where an allocation map page goes.
    fn block(&mut self, data: &[u8], internal: bool) -> Result<u64, String> {
        if data.len() > MAX_DATA {
            return Err(format!(
                "a {}-byte block was built, and {MAX_DATA} is the most a PST can hold — \
                 this is a bug in the converter, not in the file",
                data.len()
            ));
        }
        let bid = self.take_bid(internal);
        let span = (data.len() as u64 + 16).div_ceil(BLOCK_ALIGN) * BLOCK_ALIGN;
        let at = place_aligned(self.pos, span, BLOCK_ALIGN);
        if self.dry {
            self.pos = at + span;
            return Ok(bid);
        }

        let mut buf = vec![0u8; span as usize];
        buf[..data.len()].copy_from_slice(data);
        // BLOCKTRAILER: the length of the data, the signature over id and position, the
        // checksum over the data as written, and the id. MS-PST 2.2.2.8.1.
        let t = span as usize - 16;
        put16(&mut buf, t, data.len() as u16);
        put16(&mut buf, t + 2, sig(at, bid));
        put32(&mut buf, t + 4, crc32(data));
        put64(&mut buf, t + 8, bid);

        pad(&mut self.f, &mut self.pos, at).map_err(|e| self.io(e))?;
        self.f.write_all(&buf).map_err(|e| self.io(e))?;
        self.pos = at + span;

        // BBTENTRY: the block's id and offset, then its length and reference count.
        let mut e = vec![0u8; BBTENTRY];
        put64(&mut e, 0, bid);
        put64(&mut e, 8, at);
        put16(&mut e, 16, data.len() as u16);
        // Everything written here is named by exactly one parent, and a singly-referenced
        // block counts 2. No reader checks it; it is written honestly anyway.
        put16(&mut e, 18, 2);
        self.bbt.push((bid, e));
        Ok(bid)
    }

    /// Lay a node's data stream out again, and return the id that now names all of it.
    ///
    /// The stream comes in already decoded, inflated and in pieces that fit: see
    /// [`load`], and the note at the top about heaps addressing themselves by block number.
    fn put_stream(&mut self, blocks: &[Vec<u8>]) -> Result<u64, String> {
        let mut parts: Vec<(u64, u64)> = Vec::new(); // (bid, bytes it holds)
        for b in blocks {
            parts.push((self.block(b, false)?, b.len() as u64));
        }
        match parts.len() {
            0 => Ok(0),
            1 => Ok(parts[0].0),
            _ => self.xblock(&parts),
        }
    }

    /// An XBLOCK over a list of data blocks, or an XXBLOCK over XBLOCKs when one is not
    /// enough. MS-PST 2.2.2.8.3.2.
    fn xblock(&mut self, parts: &[(u64, u64)]) -> Result<u64, String> {
        if parts.len() > X_ENTRIES {
            let mut level1 = Vec::new();
            for group in parts.chunks(X_ENTRIES) {
                let bytes = group.iter().map(|(_, n)| n).sum();
                level1.push((self.xblock(group)?, bytes));
            }
            return self.array(&level1, 2);
        }
        self.array(parts, 1)
    }

    /// The body both levels share: a type, a level, a count, the bytes underneath, and
    /// then the ids.
    fn array(&mut self, parts: &[(u64, u64)], level: u8) -> Result<u64, String> {
        let mut body = vec![0u8; 8 + parts.len() * 8];
        body[0] = 0x01;
        body[1] = level;
        put16(&mut body, 2, parts.len() as u16);
        put32(
            &mut body,
            4,
            parts.iter().map(|(_, n)| n).sum::<u64>() as u32,
        );
        for (i, (bid, _)) in parts.iter().enumerate() {
            put64(&mut body, 8 + i * 8, *bid);
        }
        self.block(&body, true)
    }

    /// Rebuild a node's subnode tree: every subnode's own data and its own subnodes, then
    /// a fresh SLBLOCK naming them. MS-PST 2.2.2.8.3.3.
    fn put_subtree(&mut self, subs: &[(u32, Loaded)]) -> Result<u64, String> {
        let mut entries = Vec::new();
        for (sub_nid, s) in subs {
            let (data, below) = self.put(s)?;
            entries.push((*sub_nid, data, below));
        }
        if entries.is_empty() {
            return Ok(0);
        }
        self.slblock(&entries)
    }

    fn slblock(&mut self, entries: &[(u32, u64, u64)]) -> Result<u64, String> {
        if entries.len() > SL_ENTRIES {
            let mut level1 = Vec::new();
            for group in entries.chunks(SL_ENTRIES) {
                level1.push((group[0].0, self.slblock(group)?));
            }
            return self.siblock(&level1);
        }
        let mut body = vec![0u8; 8 + entries.len() * 24];
        body[0] = 0x02;
        put16(&mut body, 2, entries.len() as u16);
        for (i, (nid, data, sub)) in entries.iter().enumerate() {
            let e = 8 + i * 24;
            put32(&mut body, e, *nid);
            put64(&mut body, e + 8, *data);
            put64(&mut body, e + 16, *sub);
        }
        self.block(&body, true)
    }

    fn siblock(&mut self, children: &[(u32, u64)]) -> Result<u64, String> {
        if children.len() > SI_ENTRIES {
            return Err(format!(
                "a node has more than {} subnodes, which needs a third level this does \
                 not write",
                SI_ENTRIES * SL_ENTRIES
            ));
        }
        let mut body = vec![0u8; 8 + children.len() * 16];
        body[0] = 0x02;
        body[1] = 1;
        put16(&mut body, 2, children.len() as u16);
        for (i, (nid, bid)) in children.iter().enumerate() {
            let e = 8 + i * 16;
            put32(&mut body, e, *nid);
            put64(&mut body, e + 8, *bid);
        }
        self.block(&body, true)
    }
}

/// The message store's properties that say where a PST's folders are. MS-PST 2.4.3.1
/// makes three of them, the record key and the display name compulsory.
const PID_RECORD_KEY: u16 = 0x0FF9;
const PID_DISPLAY_NAME: u16 = 0x3001;
const PID_VALID_FOLDER_MASK: u16 = 0x35DF;
const PID_IPM_SUBTREE: u16 = 0x35E0;
const PID_WASTEBASKET: u16 = 0x35E3;
const PID_FINDER: u16 = 0x35E7;
const PID_PST_PASSWORD: u16 = 0x67FF;
/// The message store's node. MS-PST 2.4.1.
const NID_MESSAGE_STORE: u32 = 0x21;
/// The table a folder lists its messages in.
const NID_TYPE_CONTENTS: u8 = 0x0E;

/// An OST's message store, made into one a PST can be opened with.
///
/// An OST does not carry the store properties that say where the folders are, because
/// Exchange hands them to Outlook at run time. A PST must carry them itself. Copied
/// across as they were, the result has no `PidTagIpmSubTreeEntryId`, so SCANPST gives
/// it an empty "Top of Personal Folders" and every recovered folder sits unseen beside
/// that. The OST also stores `PidTagPstPassword` as -1, which in a PST is the checksum
/// of a password nobody set, so Outlook asks for it. Both found by the first person to
/// open a conversion in Outlook (issue #1), who also proved the fix by hand.
///
/// So the store is the one node rebuilt rather than copied: every property it had, then
/// the three entry ids, a display name if it has none, the mask saying which of those
/// are valid, and a password of 0.
fn pst_store(pst: &mut Pst, nodes: &[Node], l: &Loaded) -> Result<Loaded, String> {
    let mut props = raw_props(&Heap::new(l.data.clone(), false)?)?;
    ost_store_fixes(pst, nodes, &mut props)?;
    pc(&props, l.subs.clone())
}

/// The store properties an OST lacks and a PST needs. See [`pst_store`].
pub(crate) fn ost_store_fixes(
    pst: &mut Pst,
    nodes: &[Node],
    props: &mut Props,
) -> Result<(), String> {
    let key = match props.get(&PID_RECORD_KEY) {
        Some((_, Hnid::Heap(k))) if k.len() == 16 => k.clone(),
        _ => return Err("the message store has no record key, so no folder can be named".into()),
    };
    // An entry id in a PST is four flag bytes, the store's record key, and a node id.
    // Checked against the fixture Outlook wrote, whose IPM subtree id names node 0x8022.
    let entry = |nid: u32| -> Hnid {
        let mut e = vec![0u8; 4];
        e.extend_from_slice(&key);
        e.extend_from_slice(&nid.to_le_bytes());
        Hnid::Heap(e)
    };

    let (subtree, wastebasket, finder) = special_folders(pst, nodes)?;
    props.insert(PID_IPM_SUBTREE, (0x0102, entry(subtree)));
    props.insert(PID_WASTEBASKET, (0x0102, entry(wastebasket)));
    props.insert(PID_FINDER, (0x0102, entry(finder)));
    // FOLDER_IPM_SUBTREE_VALID | FOLDER_IPM_WASTEBASKET_VALID | FOLDER_FINDER_VALID.
    props.insert(PID_VALID_FOLDER_MASK, (0x0003, Hnid::Inline(0x89)));
    props.insert(PID_PST_PASSWORD, (0x0003, Hnid::Inline(0)));
    if !has_text(props) {
        let name: Vec<u8> = "Personal Folders"
            .encode_utf16()
            .flat_map(|c| c.to_le_bytes())
            .collect();
        props.insert(PID_DISPLAY_NAME, (0x001F, Hnid::Heap(name)));
    }
    Ok(())
}

fn has_text(props: &Props) -> bool {
    matches!(props.get(&PID_DISPLAY_NAME), Some((_, Hnid::Heap(b))) if !b.is_empty())
}

/// The mailbox's IPM subtree, its Deleted Items, and its search root, as node ids.
///
/// An OST lays its folders out as Exchange does: the root holds "Root - Mailbox", which
/// holds "IPM_SUBTREE" (the folders a person sees) and "Finder" (search folders). Those
/// two names are Exchange's own and are not translated. Deleted Items is, so it is found
/// by name first and otherwise taken to be the subtree's first-created folder, which is
/// where Exchange and Outlook both put it.
fn special_folders(pst: &mut Pst, nodes: &[Node]) -> Result<(u32, u32, u32), String> {
    let folders: Vec<(u32, u32, String)> = nodes
        .iter()
        .filter(|n| n.nid_type() == 0x02 && n.nid != NID_ROOT_FOLDER)
        .map(|n| {
            let name = read_node_pc(pst, n)
                .ok()
                .and_then(|pc| pc.str(PID_DISPLAY_NAME).map(str::to_string))
                .unwrap_or_default();
            (n.nid, n.nid_parent, name)
        })
        .collect();
    let child = |parent: u32, name: &str| {
        folders
            .iter()
            .find(|(_, p, n)| *p == parent && n == name)
            .map(|f| f.0)
    };
    let mailbox = child(NID_ROOT_FOLDER, "Root - Mailbox")
        .ok_or("no \"Root - Mailbox\" folder under the root, so there is no mailbox to point at")?;
    let subtree = child(mailbox, "IPM_SUBTREE").ok_or("no IPM_SUBTREE in the mailbox")?;
    let finder = child(mailbox, "Finder").ok_or("no Finder folder in the mailbox")?;
    // ponytail: English name, then lowest node id. A localised OST whose Deleted Items was
    // not the first folder created lands on the wrong one; Outlook then just uses that
    // folder as its wastebasket, and nothing is lost.
    let wastebasket = child(subtree, "Deleted Items")
        .or_else(|| {
            folders
                .iter()
                .filter(|(_, p, _)| *p == subtree)
                .map(|f| f.0)
                .min()
        })
        .ok_or("the IPM subtree has no folders in it at all")?;
    Ok((subtree, wastebasket, finder))
}

/// Write an OST or an ANSI PST out as a Unicode PST, node by node.
pub fn convert(
    pst: &mut Pst,
    nodes: &[Node],
    out: &str,
    on: crate::Progress,
) -> Result<Rebuilt, String> {
    // Start the ids past everything the source used. Nothing carries over — every block
    // in the output is newly built — but a fresh range costs nothing and means an id in
    // the result can never be confused with an id in the file it came from.
    let first = (nodes
        .iter()
        .map(|n| n.bid_data.max(n.bid_sub))
        .max()
        .unwrap_or(0)
        >> 2)
        + 1;
    let ansi = pst.is_ansi();
    let mut o = Out::new(out, first)?;

    let mut nbt: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut dropped_nodes = 0;
    let mut keep = nodes.to_vec();
    keep.sort_by_key(|n| n.nid);

    for (i, n) in keep.iter().enumerate() {
        on(i as u64 + 1, keep.len() as u64);
        let what = format!("node 0x{:X}", n.nid);
        // A node whose data will not come out of the OST is left out and named, rather
        // than taking the whole conversion down with it.
        let built = load(pst, n, &mut o.problems).and_then(|mut l| {
            // The store of an OST is rebuilt rather than copied; see `pst_store`. An ANSI
            // PST's store already is one, with a password its owner may have set.
            if n.nid == NID_MESSAGE_STORE && !ansi {
                match pst_store(pst, &keep, &l) {
                    Ok(store) => l = store,
                    Err(e) => o.problems.push(format!(
                        "The message store was copied as it was, which Outlook will show as \
                         an empty mailbox until SCANPST has been run over it: {e}"
                    )),
                }
            }
            o.put(&l)
        });
        match built {
            Ok((data, sub)) => {
                // NBTENTRY: the id, what holds its data, what holds its subnodes, and the
                // folder it belongs to.
                let mut e = vec![0u8; NBTENTRY];
                put64(&mut e, 0, n.nid as u64);
                put64(&mut e, 8, data);
                put64(&mut e, 16, sub);
                put32(&mut e, 24, n.nid_parent);
                nbt.push((n.nid as u64, e));
            }
            Err(e) => {
                dropped_nodes += 1;
                o.problems.push(format!("{what} was left out: {e}"));
            }
        }
    }
    if nbt.is_empty() {
        return Err("no node could be read out of this file — there is nothing to convert".into());
    }

    let have: std::collections::HashSet<u64> = nbt.iter().map(|(k, _)| *k).collect();
    let missing: Vec<String> = ESSENTIAL
        .iter()
        .filter(|(nid, _)| !have.contains(&(*nid as u64)))
        .map(|(nid, what)| format!("{what} (node 0x{nid:X})"))
        .collect();

    let node_count = nbt.len();
    let problems = std::mem::take(&mut o.problems);
    let (eof, blocks) = finish(o, pst, nbt)?;

    Ok(Rebuilt {
        nodes: node_count,
        blocks,
        dropped_blocks: 0,
        dropped_nodes,
        missing,
        bytes: eof,
        converted: true,
        source: if ansi {
            "an ANSI PST (Outlook 97-2002)"
        } else {
            "an Outlook 2013 OST"
        },
        problems,
    })
}

/// Write the two B-trees after the blocks, then the real header over the placeholder.
/// Returns where the file ends and how many blocks are in it.
///
/// Shared by a conversion and a split, which end the same way: a Unicode 512-byte-page
/// PST whose blocks went out plain, whatever the source was.
pub(crate) fn finish(
    mut o: Out,
    pst: &mut Pst,
    mut nbt: Vec<(u64, Vec<u8>)>,
) -> Result<(u64, usize), String> {
    // A B-tree is built from its leaves in key order.
    nbt.sort_by_key(|(k, _)| *k);
    let blocks = o.bbt.len();
    let bbt = std::mem::take(&mut o.bbt);
    let nids: Vec<u32> = nbt.iter().map(|(k, _)| *k as u32).collect();
    let runs: Vec<(u64, u64)> = bbt
        .iter()
        .map(|(_, e)| (u64le(e, 8), block_span(u16le(e, 16))))
        .collect();
    let mut next = o.pos;
    let mut next_bid = o.next << 2;
    let (nbt_bid, nbt_at, nbt_pages) =
        build_tree(nbt, NBTENTRY, PTYPE_NBT, &mut next, &mut next_bid);
    let (bbt_bid, bbt_at, bbt_pages) =
        build_tree(bbt, BBTENTRY, PTYPE_BBT, &mut next, &mut next_bid);

    for (at, page) in nbt_pages.iter().chain(bbt_pages.iter()) {
        pad(&mut o.f, &mut o.pos, *at).map_err(|e| o.io(e))?;
        o.f.write_all(page).map_err(|e| o.io(e))?;
        o.pos += page.len() as u64;
    }
    let eof = crate::maps::file_end(o.pos);
    pad(&mut o.f, &mut o.pos, eof).map_err(|e| o.io(e))?;

    // Now the header, over the placeholder left at the front. Most of it is the source's
    // and none of this code's business; what changes is what the file now *is*.
    let mut header = pst.header_bytes()?;
    put16(&mut header, 8, MAGIC_PST); // wMagicClient: this is a PST now
    put16(&mut header, 10, VER_UNICODE); // wVer: 512-byte pages
    put16(&mut header, 12, VER_CLIENT); // wVerClient to match
    header[513] = 0; // bCryptMethod: the blocks went out plain
    let pages = nbt_pages
        .iter()
        .chain(&bbt_pages)
        .map(|(at, _)| (*at, PAGE));
    let laid = Laid {
        nbt: (nbt_bid, nbt_at),
        bbt: (bbt_bid, bbt_at),
        next_bid,
        eof,
        nodes: &mut nids.into_iter(),
        runs: &mut runs.into_iter().chain(pages),
    };
    let name = o.name.clone();
    let io = |e: std::io::Error| format!("{name}: {e}");
    crate::maps::seal(&mut o.f, header, laid).map_err(io)?;
    let f = o.f.into_inner().map_err(|e| format!("{name}: {e}"))?;
    // On disk, not only handed to the OS: a split reads each part back to check it, and
    // a part that a power cut could still take away should not be called finished.
    f.sync_all().map_err(io)?;
    Ok((eof, blocks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ltp::read_tc;

    /// Every block of a node's data stream, so the two files can be held against each
    /// other at the level the conversion actually promises: the same bytes, in the same
    /// blocks, in the same order.
    fn stream(p: &mut Pst, bid: u64) -> Vec<Vec<u8>> {
        if bid == 0 {
            return Vec::new();
        }
        p.node_blocks(bid).expect("a stream should read back")
    }

    /// Compare a subnode tree in the source against the one in the output: the same local
    /// ids, each with the same data and the same tree under it. The block ids differ by
    /// design — every one of them is new — so the comparison is on what they hold.
    fn same_subtree(a: &mut Pst, ab: u64, b: &mut Pst, bb: u64, what: &str) {
        let mut sa: Vec<_> = a
            .subnodes(ab)
            .expect("source subnodes")
            .into_iter()
            .collect();
        let mut sb: Vec<_> = b
            .subnodes(bb)
            .expect("output subnodes")
            .into_iter()
            .collect();
        sa.sort_by_key(|(k, _)| *k);
        sb.sort_by_key(|(k, _)| *k);
        assert_eq!(
            sa.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            sb.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            "{what}: different subnodes"
        );
        for ((nid, x), (_, y)) in sa.iter().zip(sb.iter()) {
            assert_eq!(
                stream(a, x.data),
                stream(b, y.data),
                "{what}: subnode 0x{nid:X} holds different bytes"
            );
            same_subtree(a, x.sub, b, y.sub, &format!("{what} / 0x{nid:X}"));
        }
    }

    /// The milestone, checked at the level it is written at: an OST goes in, a PST comes
    /// out, and every node in it holds the same bytes in the same blocks.
    ///
    /// The block boundaries are asserted, not just the contents. A heap addresses its own
    /// allocations by block number, so a stream that came back with the same bytes split
    /// differently would parse and answer wrongly — which is the failure this whole module
    /// is arranged to avoid, and the one a bytes-only comparison would sail past.
    #[test]
    fn an_ost_converts_to_a_pst_holding_the_same_mail() {
        let src = "tests/data/example-2013.ost";
        if !std::path::Path::new(src).exists() {
            eprintln!("skipping: run tests/fetch-fixtures.ps1");
            return;
        }
        let mut ost = Pst::open(src).expect("fixture should open");
        assert!(!ost.is_small_page(), "the fixture should be a 4K-page OST");
        let nodes = ost.nodes();

        let out = std::env::temp_dir().join("pstfree-converted.pst");
        let out = out.to_str().unwrap();
        let r = convert(&mut ost, &nodes, out, &mut |_, _| {}).expect("conversion should work");
        assert!(r.converted, "it should say it converted");
        assert!(r.missing.is_empty(), "converted without {:?}", r.missing);
        assert_eq!(r.dropped_nodes, 0, "a node was left behind");
        assert!(r.problems.is_empty(), "{:?}", r.problems);

        let mut pst = Pst::open(out).expect("the converted file should open");
        assert!(
            pst.is_small_page(),
            "the output should be a 512-byte-page file"
        );
        assert!(!pst.is_ost, "the output should say it is a PST");
        assert_eq!(pst.crypt, crate::ndb::Crypt::None, "blocks went out plain");

        crate::maps::check(out);

        let after = pst.nodes();
        assert_eq!(after.len(), nodes.len(), "a node went missing");
        let by_nid: std::collections::BTreeMap<u32, Node> =
            after.iter().map(|n| (n.nid, *n)).collect();

        for n in &nodes {
            let m = by_nid[&n.nid];
            assert_eq!(
                m.nid_parent, n.nid_parent,
                "node 0x{:X} changed parent",
                n.nid
            );
            // Two kinds of node are rebuilt on purpose. The store has a test of its own,
            // and a contents table gains columns and has to keep everything it had.
            if n.nid_type() == NID_TYPE_CONTENTS {
                let was = read_tc(&mut ost, n.bid_data, n.bid_sub).unwrap();
                let now = read_tc(&mut pst, m.bid_data, m.bid_sub).unwrap();
                assert_eq!(was.rows.len(), now.rows.len(), "node 0x{:X}", n.nid);
                for (a, b) in was.rows.iter().zip(&now.rows) {
                    let (x, y) = (format!("{:?}", a.props), format!("{:?}", b.props));
                    assert_eq!((a.id, x), (b.id, y), "node 0x{:X}", n.nid);
                }
                let tags = crate::repage::columns(&mut pst, &m);
                assert!(tags.is_sorted(), "node 0x{:X}: {tags:X?}", n.nid);
                for want in crate::repage::REPLICATION {
                    assert!(tags.contains(&want), "node 0x{:X}: {tags:X?}", n.nid);
                }
            } else if n.nid != NID_MESSAGE_STORE {
                assert_eq!(
                    stream(&mut ost, n.bid_data),
                    stream(&mut pst, m.bid_data),
                    "node 0x{:X} holds different bytes",
                    n.nid
                );
            }
            same_subtree(
                &mut ost,
                n.bid_sub,
                &mut pst,
                m.bid_sub,
                &format!("node 0x{:X}", n.nid),
            );
        }
        let _ = std::fs::remove_file(out);
    }

    /// Issue #1: the converted store must say where the folders are, and must not ask
    /// for a password. Checked against the OST's own layout, and the entry id shape
    /// against a store Outlook itself wrote.
    #[test]
    fn a_converted_store_points_at_the_mailbox_and_has_no_password() {
        let (src, native) = ("tests/data/example-2013.ost", "tests/data/dist-list.pst");
        if !std::path::Path::new(src).exists() || !std::path::Path::new(native).exists() {
            eprintln!("skipping: run tests/fetch-fixtures.ps1");
            return;
        }
        let bytes = |pc: &crate::ltp::Pc, id: u16| match pc.props.get(&id) {
            Some(crate::ltp::Value::Bytes(b)) => b.clone(),
            other => panic!("0x{id:04X} is {other:?}"),
        };
        let store = |p: &mut Pst| {
            let n = p.nodes().into_iter().find(|n| n.nid == 0x21).unwrap();
            read_node_pc(p, &n).expect("the store should read")
        };
        let entry = |key: &[u8], nid: u32| [&[0u8; 4][..], key, &nid.to_le_bytes()[..]].concat();

        // The shape, from a file Outlook wrote: its subtree is node 0x8022.
        let mut outlook = Pst::open(native).unwrap();
        let pc = store(&mut outlook);
        let key = bytes(&pc, PID_RECORD_KEY);
        assert_eq!(bytes(&pc, PID_IPM_SUBTREE), entry(&key, 0x8022));

        let mut ost = Pst::open(src).unwrap();
        let nodes = ost.nodes();
        let before = store(&mut ost);
        assert_eq!(before.int(PID_PST_PASSWORD), Some(-1), "the OST carries -1");
        assert!(!before.props.contains_key(&PID_IPM_SUBTREE));

        let out = std::env::temp_dir().join("pstfree-store.pst");
        let out = out.to_str().unwrap();
        let r = convert(&mut ost, &nodes, out, &mut |_, _| {}).unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);

        let mut pst = Pst::open(out).unwrap();
        let after = store(&mut pst);
        let key = bytes(&after, PID_RECORD_KEY);
        assert_eq!(after.int(PID_PST_PASSWORD), Some(0));
        // Root - Mailbox\IPM_SUBTREE, its Deleted Items, and Root - Mailbox\Finder.
        assert_eq!(bytes(&after, PID_IPM_SUBTREE), entry(&key, 0x2142));
        assert_eq!(bytes(&after, PID_WASTEBASKET), entry(&key, 0x2162));
        assert_eq!(bytes(&after, PID_FINDER), entry(&key, 0x20E2));
        assert_eq!(after.int(PID_VALID_FOLDER_MASK), Some(0x89));
        assert_eq!(after.str(PID_DISPLAY_NAME), Some("Personal Folders"));
        // Everything else the OST's store held comes across unchanged.
        let rewritten = [
            PID_IPM_SUBTREE,
            PID_WASTEBASKET,
            PID_FINDER,
            PID_VALID_FOLDER_MASK,
            PID_PST_PASSWORD,
            PID_DISPLAY_NAME,
        ];
        for (id, v) in before
            .props
            .iter()
            .filter(|(id, _)| !rewritten.contains(id))
        {
            assert_eq!(
                format!("{:?}", Some(v)),
                format!("{:?}", after.props.get(id)),
                "0x{id:04X} changed"
            );
        }
        let _ = std::fs::remove_file(out);
    }

    /// The two levels no fixture reaches: a stream too long for one XBLOCK, and a node
    /// with more subnodes than one SLBLOCK holds.
    ///
    /// A 20MB attachment needs the first and nothing smaller does, so it is exactly the
    /// path that would be found by a user rather than by a test. Driven directly, because
    /// manufacturing an OST big enough to reach it is a bigger job than checking the
    /// arithmetic that decides it.
    #[test]
    fn the_second_level_of_each_tree_is_built_when_one_is_not_enough() {
        let path = std::env::temp_dir().join("pstfree-levels.bin");
        let path = path.to_str().unwrap();

        // Enough pieces for three XBLOCKs and an XXBLOCK over them.
        let mut o = Out::new(path, 1).expect("temp file");
        let parts: Vec<(u64, u64)> = (0..X_ENTRIES as u64 * 2 + 5)
            .map(|i| (i * 4, 100))
            .collect();
        let before = o.bbt.len();
        o.xblock(&parts).expect("an XXBLOCK should be built");
        let made = o.bbt.len() - before;
        assert_eq!(made, 4, "three XBLOCKs and one XXBLOCK");
        let last = o.bbt.len() - 1;
        let top = read_back(&mut o, path, last);
        assert_eq!(top[0], 0x01, "the top of a data tree is btype 0x01");
        assert_eq!(top[1], 2, "and level 2, which is what makes it an XXBLOCK");
        assert_eq!(
            u16::from_le_bytes([top[2], top[3]]),
            3,
            "over three XBLOCKs"
        );
        assert_eq!(
            u32::from_le_bytes([top[4], top[5], top[6], top[7]]) as u64,
            parts.len() as u64 * 100,
            "an XXBLOCK counts every byte underneath it"
        );

        // And enough subnodes for two SLBLOCKs under an SIBLOCK.
        let entries: Vec<(u32, u64, u64)> = (0..SL_ENTRIES as u32 + 1).map(|i| (i, 4, 0)).collect();
        let before = o.bbt.len();
        o.slblock(&entries).expect("an SIBLOCK should be built");
        let made = o.bbt.len() - before;
        assert_eq!(made, 3, "two SLBLOCKs and one SIBLOCK");
        let last = o.bbt.len() - 1;
        let top = read_back(&mut o, path, last);
        assert_eq!(top[0], 0x02, "a subnode tree is btype 0x02");
        assert_eq!(top[1], 1, "and level 1, which is what makes it an SIBLOCK");
        assert_eq!(u16::from_le_bytes([top[2], top[3]]), 2, "over two SLBLOCKs");

        let _ = std::fs::remove_file(path);
    }

    /// Pull one written block's data back off disk, by the offset and length its own BBT
    /// entry records.
    fn read_back(o: &mut Out, path: &str, which: usize) -> Vec<u8> {
        o.f.flush().expect("flush");
        let e = &o.bbt[which].1;
        let at = u64::from_le_bytes(e[8..16].try_into().unwrap());
        let cb = u16::from_le_bytes([e[16], e[17]]) as usize;
        let all = std::fs::read(path).expect("the temp file should read");
        all[at as usize..at as usize + cb].to_vec()
    }
}
