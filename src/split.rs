//! Cut one PST into several, by size or by date.
//!
//! The reason anybody wants this is almost always a limit somewhere else: an import that
//! refuses files over some size, a mailbox quota, an archive that should be one file a
//! year, or a 50GB PST that Outlook has started to take minutes to open. The payware sells
//! it as "PST Splitter", at the usual price.
//!
//! **The source is never written to.** It is opened read-only, as every command here
//! opens it. Every part is created with `create_new`, which refuses a name that already
//! exists — and the source always exists, so no route through a path, a link or a second
//! name for the same folder can make a part land on top of it. Its size and modification
//! time are taken before anything happens and checked again at the end.
//!
//! **Every message goes into exactly one part, unchanged.** A part is a whole PST: the
//! message store, every folder, every table, the named-property map, the associated
//! (hidden) messages that hold views and rules — all of those go into every part, because
//! a part without them is not a mailbox. The *mail* is what is divided. Each message's data
//! stream and subnode tree, which is to say its properties, body, recipients and
//! attachments, is copied byte for byte into the one part it belongs to.
//!
//! What has to change, and the only thing, is what lists the mail. A folder's contents
//! table has a row for every message in it, and Outlook shows the table, not the nodes —
//! so a part whose tables still listed every message would show mail it does not have, and
//! fail to open it. Each contents table is therefore rewritten to keep only the rows of
//! messages in that part, and the counts a folder carries of itself, in its own properties
//! and in its parent's hierarchy table, are set to match. Nothing else in a table moves:
//! the heap is edited allocation by allocation, so every heap id in every remaining row
//! still points where it did.
//!
//! And then it checks. Every part is opened again and read back against the source: each
//! message byte for byte, each one counted so that a message in two parts or in none is
//! an error rather than a statistic, and every table checked for rows that point at mail
//! the part does not hold.

use crate::convert::{finish, load, ost_store_fixes, Loaded, Out, MAX_DATA};
use crate::ltp::{civil, points_out, read_node_pc, read_tc, Heap};
use crate::maps::file_end;
use crate::ndb::{crc32, Node, Pst};
use crate::repage::{pc, raw_props, Hnid};
use crate::repair::{put32, put64, AMAP_EVERY, MAP_SLOTS, NBTENTRY, PAGE};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const NID_TYPE_FOLDER: u8 = 0x02;
const NID_TYPE_SEARCH_FOLDER: u8 = 0x03;
const NID_TYPE_MESSAGE: u8 = 0x04;
const NID_TYPE_HIERARCHY: u8 = 0x0D;
const NID_TYPE_CONTENTS: u8 = 0x0E;
const NID_TYPE_SEARCH_CONTENTS: u8 = 0x10;
const NID_MESSAGE_STORE: u32 = 0x21;

const PID_RECORD_KEY: u16 = 0x0FF9;
const PID_DISPLAY_NAME: u16 = 0x3001;
const PID_CONTENT_COUNT: u16 = 0x3602;
const PID_UNREAD_COUNT: u16 = 0x3603;
const PID_MESSAGE_FLAGS: u16 = 0x0E07;
const MSGFLAG_READ: i64 = 0x01;
const PID_DELIVERY_TIME: u16 = 0x0E06;
const PID_SUBMIT_TIME: u16 = 0x0039;
const PID_CREATION_TIME: u16 = 0x3007;
const PID_LAST_MODIFIED: u16 = 0x3008;

/// A heap's signature byte, and the two structures this module edits inside heaps.
const HN_SIGNATURE: u8 = 0xEC;
const BTH_SIGNATURE: u8 = 0xB5;
const TC_SIGNATURE: u8 = 0x7C;

/// Whether a node's data is a table context: a heap whose client says so.
///
/// Asked rather than assumed from the node type, because a node type does not settle it.
/// The `dist-list.pst` fixture, which Outlook wrote, has a node typed as a search contents
/// table whose heap is client type 0xAC — a search structure MS-PST lists only as
/// reserved. That is not a table, has no rows to cut, and goes into every part as it is.
fn is_table(l: &Loaded) -> bool {
    l.data
        .first()
        .is_some_and(|b| b.len() > 3 && b[2] == HN_SIGNATURE && b[3] == TC_SIGNATURE)
}

/// How a split divides time.
#[derive(Debug, Clone, PartialEq)]
pub enum Period {
    Year,
    Quarter,
    Month,
    /// Explicit boundaries, as FILETIMEs, in rising order. N cuts make N+1 periods.
    Cuts(Vec<u64>),
}

/// What to split by. Either or both: by date first, then any period over the size cap is
/// cut again by size.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The most a part may hold, in bytes, as the file on disk.
    pub max_bytes: Option<u64>,
    pub by: Option<Period>,
}

/// One file written.
#[derive(Debug, Clone)]
pub struct Part {
    pub path: String,
    pub label: String,
    pub messages: usize,
    pub bytes: u64,
    /// The earliest and latest message date in it, as FILETIMEs; 0 when none had one.
    pub first: u64,
    pub last: u64,
    /// One message on its own that is bigger than the cap. A message cannot be divided,
    /// so it gets a part to itself and this says so.
    pub oversize: bool,
}

pub struct Split {
    pub parts: Vec<Part>,
    /// Non-message nodes that could not be read out of the source, and so are in no part.
    /// Each is also named in `problems`.
    pub left_out: Vec<u32>,
    /// Every message the source holds.
    pub messages: usize,
    /// Anything that had to be done at a cost, named. Empty in the ordinary case.
    pub problems: Vec<String>,
    /// What the read-back proved. See [`check`].
    pub checked: Checked,
}

/// What a split reports as it goes, so a front end can show it.
///
/// Three counted phases, because a split of a big mailbox is three long jobs in a row, and
/// one bar over the middle one leaves the other two looking like a hang: reading every
/// message's date before anything is written, writing, and reading every part back. And a
/// line for each part as it is finished, so a split stopped halfway still shows how far
/// it got.
pub enum Event<'a> {
    /// Messages whose date and read flag have been read, of all of them.
    Reading(u64, u64),
    /// Messages written, across all the parts, of all of them.
    Writing(u64, u64),
    /// A part, finished and closed on disk. Not yet checked.
    Wrote(&'a Part),
    /// Messages read back out of the parts and compared with the source.
    Checking(u64, u64),
}

/// What reading every part back against the source established.
#[derive(Debug, Clone, Default)]
pub struct Checked {
    /// Messages found in exactly one part and identical there to the source.
    pub messages: usize,
    /// Folders whose contents table lists exactly that part's share of the source's rows.
    pub tables: usize,
}

/// A size as a person writes one: `2GB`, `1.5 GB`, `500MB`, `700m`, or plain bytes.
///
/// Binary units, because that is what Windows and Outlook mean by them: the 50GB PST
/// limit Outlook enforces is 50 × 1024³ bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim().to_ascii_lowercase().replace(' ', "");
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match unit {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let v = n * mult;
    (v.is_finite() && v >= 1.0).then_some(v as u64)
}

/// `year`, `quarter`, `month`, or one or more dates to cut at: `2019-01-01,2021-06-30`.
pub fn parse_period(s: &str) -> Result<Period, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "year" | "yearly" | "years" => return Ok(Period::Year),
        "quarter" | "quarterly" | "quarters" => return Ok(Period::Quarter),
        "month" | "monthly" | "months" => return Ok(Period::Month),
        _ => {}
    }
    let mut cuts = Vec::new();
    for d in s.split(',').map(str::trim).filter(|d| !d.is_empty()) {
        cuts.push(parse_date(d).ok_or_else(|| {
            format!("\"{d}\" is not a date: use YYYY-MM-DD, or year, quarter or month")
        })?);
    }
    if cuts.is_empty() {
        return Err("--by needs year, quarter, month, or dates like 2019-01-01".into());
    }
    cuts.sort_unstable();
    cuts.dedup();
    Ok(Period::Cuts(cuts))
}

/// Midnight UTC at the start of a `YYYY-MM-DD`, as a FILETIME.
fn parse_date(s: &str) -> Option<u64> {
    let mut it = s.split('-');
    let (y, m, d): (i64, i64, i64) = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    if it.next().is_some() || !(1601..=9999).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let days_in = [
        31,
        28 + i64::from(y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=days_in[m as usize - 1]).contains(&d) {
        return None;
    }
    // Hinnant's days-from-civil, the inverse of `ltp::civil`.
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + 11_644_473_600;
    u64::try_from(secs).ok().map(|s| s * 10_000_000)
}

fn ymd(ft: u64) -> String {
    let (y, m, d, ..) = civil(ft);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Which period a date falls in: a key that sorts the periods in order, and the label
/// that goes in the file name. Undated mail sorts last, under its own label.
fn period_of(p: &Period, ft: u64) -> (u64, String) {
    if ft == 0 {
        return (u64::MAX, "undated".into());
    }
    let (y, m, ..) = civil(ft);
    let y = y.max(0) as u64;
    let m = m.max(1) as u64;
    match p {
        Period::Year => (y * 100, format!("{y:04}")),
        Period::Quarter => {
            let q = (m - 1) / 3 + 1;
            (y * 100 + q, format!("{y:04}-Q{q}"))
        }
        Period::Month => (y * 100 + m, format!("{y:04}-{m:02}")),
        Period::Cuts(cuts) => {
            let i = cuts.partition_point(|c| *c <= ft);
            let label = match i {
                0 => format!("before-{}", ymd(cuts[0])),
                i if i == cuts.len() => format!("from-{}", ymd(cuts[i - 1])),
                i => format!("{}-to-{}", ymd(cuts[i - 1]), ymd(cuts[i])),
            };
            (i as u64, label)
        }
    }
}

/// The date a message is filed under: when it arrived, else when it was sent, else when
/// it was made, else when it last changed. A draft has only the last two; a calendar item
/// has a delivery time that is when it was created, which is the right answer for an
/// archive split.
fn message_date(pc: &crate::ltp::Pc) -> u64 {
    [
        PID_DELIVERY_TIME,
        PID_SUBMIT_TIME,
        PID_CREATION_TIME,
        PID_LAST_MODIFIED,
    ]
    .iter()
    .find_map(|id| pc.time(*id).filter(|t| *t != 0))
    .unwrap_or(0)
}

/// The size and modification time of a file, to prove afterwards that nothing changed it.
fn fingerprint(path: &str) -> Result<(u64, Option<std::time::SystemTime>), String> {
    let m = std::fs::metadata(path).map_err(|e| format!("{path}: {e}"))?;
    Ok((m.len(), m.modified().ok()))
}

/// A message, as the split knows it before reading its contents.
struct Msg {
    node: Node,
    date: u64,
    unread: bool,
}

/// Cut `pst` into parts in `dir`, named after `source`, and check every one of them.
///
/// `source` is the path `pst` was opened from. It is needed for two things only: its name
/// stem, for the parts', and its fingerprint, to prove at the end that it is untouched.
pub fn split(
    pst: &mut Pst,
    nodes: &[Node],
    source: &str,
    dir: &str,
    plan: &Plan,
    on: &mut dyn FnMut(Event),
) -> Result<Split, String> {
    if plan.max_bytes.is_none() && plan.by.is_none() {
        return Err("nothing to split by: give a size, a period, or both".into());
    }
    let before = fingerprint(source)?;

    // Every folder this run is about to make, deepest first: `create_dir_all` can make
    // several, and a failed run takes all of them back.
    let made_dirs: Vec<std::path::PathBuf> = std::path::Path::new(dir)
        .ancestors()
        .filter(|a| !a.as_os_str().is_empty())
        .take_while(|a| !a.exists())
        .map(|a| a.to_path_buf())
        .collect();
    std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    // Taking back a failed run: its own parts, and the folders it made. Only ever empty
    // folders — `remove_dir` refuses anything else, so nothing that was there is touched.
    let undo = |created: &[String]| {
        for p in created {
            let _ = std::fs::remove_file(p);
        }
        for d in &made_dirs {
            let _ = std::fs::remove_dir(d);
        }
    };
    let stem = std::path::Path::new(source)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mailbox")
        .to_string();

    let mut created: Vec<String> = Vec::new();
    // A panic is a bug, but a bug must not be what leaves half a set of parts on disk:
    // it is caught, turned into an error, and cleaned up after like any other.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        split_into(pst, nodes, dir, &stem, plan, on, &mut created)
    }))
    .unwrap_or_else(|_| {
        Err(
            "pstfree hit an internal error while splitting; the parts it had written have \
             been deleted and the source is as it was"
                .into(),
        )
    });
    let mut s = match r {
        Ok(s) => s,
        Err(e) => {
            // Every file in `created` was made by this run with `create_new`, so it is
            // this run's to take away. Half a set of parts looks like a set of parts.
            undo(&created);
            return Err(e);
        }
    };

    let left_out: HashSet<u32> = s.left_out.iter().copied().collect();
    match check(pst, nodes, &s.parts, &left_out, &mut |done, total| {
        on(Event::Checking(done, total))
    }) {
        Ok(c) => s.checked = c,
        Err(errors) => {
            undo(&created);
            return Err(format!(
                "the parts did not check out against the source, so they have been deleted \
                 and the source is as it was:\n  - {}",
                errors.join("\n  - ")
            ));
        }
    }

    if fingerprint(source)? != before {
        // Cannot happen — the source is only ever opened for reading — and it is checked
        // anyway, because the one promise this command makes above all others is this.
        return Err(format!(
            "{source} changed size or modification time while it was being split. pstfree \
             only ever opens it for reading, so something else wrote to it: check it before \
             relying on these parts."
        ));
    }
    Ok(s)
}

fn split_into(
    pst: &mut Pst,
    nodes: &[Node],
    dir: &str,
    stem: &str,
    plan: &Plan,
    on: &mut dyn FnMut(Event),
    created: &mut Vec<String>,
) -> Result<Split, String> {
    let mut problems = Vec::new();

    // Read every message's date and read flag first: the date decides where it goes, and
    // the flag is the one thing a folder's unread count is made of.
    let mut msgs = Vec::new();
    let count = nodes
        .iter()
        .filter(|n| n.nid_type() == NID_TYPE_MESSAGE)
        .count() as u64;
    for (i, n) in nodes
        .iter()
        .filter(|n| n.nid_type() == NID_TYPE_MESSAGE)
        .enumerate()
    {
        on(Event::Reading(i as u64 + 1, count));
        let (date, unread) = match read_node_pc(pst, n) {
            Ok(pc) => (
                message_date(&pc),
                pc.int(PID_MESSAGE_FLAGS)
                    .is_some_and(|f| f & MSGFLAG_READ == 0),
            ),
            // Unreadable properties do not stop the message being copied: its bytes go
            // across exactly as they are, undated, and the check still compares them.
            Err(_) => (0, false),
        };
        msgs.push(Msg {
            node: *n,
            date,
            unread,
        });
    }
    if msgs.is_empty() {
        return Err("this file has no messages in it, so there is nothing to split".into());
    }
    let total = msgs.len();
    let unread: HashMap<u32, bool> = msgs.iter().map(|m| (m.node.nid, m.unread)).collect();

    // Everything that is not a message goes into every part, so it is read once.
    let mut structure: Vec<(Node, Loaded)> = Vec::new();
    let mut left_out = Vec::new();
    for n in nodes.iter().filter(|n| n.nid_type() != NID_TYPE_MESSAGE) {
        match load(pst, n, &mut problems) {
            Ok(l) => structure.push((*n, l)),
            Err(e) => {
                left_out.push(n.nid);
                problems.push(format!(
                    "node 0x{:X} ({}) could not be read and is in none of the parts: {e}",
                    n.nid,
                    crate::ndb::nid_type_name(n.nid_type())
                ));
            }
        }
    }
    structure.sort_by_key(|(n, _)| n.nid);

    // The periods, in order, each with its messages in date order. Without a period it is
    // one group, still in date order, so that a size split hands back parts that each
    // cover a stretch of time rather than a scatter of it.
    let mut groups: BTreeMap<(u64, String), Vec<Msg>> = BTreeMap::new();
    for m in msgs {
        let key = match &plan.by {
            Some(p) => period_of(p, m.date),
            None => (0, String::new()),
        };
        groups.entry(key).or_default().push(m);
    }
    for g in groups.values_mut() {
        // Undated mail last, then oldest first, then by id so the order is the same on
        // every run.
        g.sort_by_key(|m| (m.date == 0, m.date, m.node.nid));
    }

    let first_bid = (nodes
        .iter()
        .map(|n| n.bid_data.max(n.bid_sub))
        .max()
        .unwrap_or(0)
        >> 2)
        + 1;

    let mut parts = Vec::new();
    let mut done = 0u64;
    for ((_, label), group) in groups {
        let mut index = 0usize;
        let mut it = group.into_iter().peekable();
        while it.peek().is_some() {
            index += 1;
            let name = match (plan.max_bytes.is_some(), label.is_empty()) {
                (true, true) => format!("{stem}-{index:03}.pst"),
                (true, false) => format!("{stem}-{label}-{index:03}.pst"),
                (false, _) => format!("{stem}-{label}.pst"),
            };
            let path = std::path::Path::new(dir)
                .join(&name)
                .to_string_lossy()
                .into_owned();
            let part_label = match (label.is_empty(), plan.max_bytes.is_some()) {
                (true, _) => format!("part {index}"),
                (false, true) => format!("{label} part {index}"),
                (false, false) => label.clone(),
            };

            let mut o = Out::create_new(&path, first_bid)?;
            created.push(path.clone());

            // What the rest of the part will cost once its last message is in: every
            // structural node as it is now (filtering only ever makes a table smaller),
            // plus slack for the map slots it may have to step over wherever it lands.
            let all: Vec<&Loaded> = structure.iter().map(|(_, l)| l).collect();
            let start = o.pos;
            let (end, structure_blocks) = o.measure(&all)?;
            let structure_bytes = slack(end - start);
            if let Some(cap) = plan.max_bytes {
                let least = file_end(
                    start
                        + structure_bytes
                        + trees(structure.len() as u64 + 1, structure_blocks + 1),
                );
                if least > cap {
                    return Err(format!(
                        "a part cannot be made under {cap} bytes: the folders, tables and \
                         settings every part has to carry need up to {least} bytes before any \
                         mail goes in. Give a bigger --max-size."
                    ));
                }
            }

            let mut members: Vec<Msg> = Vec::new();
            let mut nbt: Vec<(u64, Vec<u8>)> = Vec::new();
            let mut oversize = false;
            while let Some(m) = it.peek() {
                let l = match load(pst, &m.node, &mut problems) {
                    Ok(l) => l,
                    Err(e) => {
                        return Err(format!(
                            "message 0x{:X} could not be read out of the source, and a split \
                             that quietly left it behind would be exactly the thing this \
                             promises not to do: {e}. Run --verify, and --rebuild to a new \
                             file first if it reports damage.",
                            m.node.nid
                        ))
                    }
                };
                if let Some(cap) = plan.max_bytes {
                    let (end, blocks) = o.measure(&[&l])?;
                    let nodes_after = structure.len() + members.len() + 1;
                    let blocks_after = o.bbt.len() as u64 + blocks + structure_blocks;
                    let need =
                        file_end(end + structure_bytes + trees(nodes_after as u64, blocks_after));
                    if need > cap {
                        if !members.is_empty() {
                            break; // this part is full; the message starts the next one
                        }
                        oversize = true;
                    }
                }
                let m = it.next().expect("peeked");
                let (data, sub) = o.put(&l)?;
                nbt.push((m.node.nid as u64, nbt_entry(&m.node, data, sub)));
                members.push(m);
                done += 1;
                on(Event::Writing(done, total as u64));
                if oversize {
                    break; // a part to itself
                }
            }

            let ids: HashSet<u32> = members.iter().map(|m| m.node.nid).collect();
            write_structure(
                pst,
                nodes,
                &structure,
                &ids,
                &unread,
                &part_label,
                &mut o,
                &mut nbt,
                &mut problems,
            )?;
            problems.append(&mut o.problems);
            let (bytes, _) = finish(o, pst, nbt)?;

            // `oversize` was a prediction made with room to spare; whether the file
            // really is over is what gets reported.
            let oversize = oversize && plan.max_bytes.is_some_and(|cap| bytes > cap);
            if let Some(cap) = plan.max_bytes {
                if bytes > cap && !oversize {
                    return Err(format!(
                        "{path} came to {bytes} bytes against a limit of {cap}. The size is \
                         worked out before each message is written, so this is a bug in \
                         pstfree, not in the file."
                    ));
                }
                if oversize {
                    problems.push(format!(
                        "{name} holds one message on its own, which at {bytes} bytes is over \
                         the limit by itself. A message cannot be divided between files."
                    ));
                }
            }
            let dates: Vec<u64> = members.iter().map(|m| m.date).filter(|d| *d != 0).collect();
            let part = Part {
                path,
                label: part_label,
                messages: members.len(),
                bytes,
                first: dates.iter().copied().min().unwrap_or(0),
                last: dates.iter().copied().max().unwrap_or(0),
                oversize,
            };
            on(Event::Wrote(&part));
            parts.push(part);
        }
    }

    // A conversion from an OST reports the same structural problem in every part it
    // writes; once is enough to read it.
    let mut seen = HashSet::new();
    problems.retain(|p| seen.insert(p.clone()));
    Ok(Split {
        parts,
        left_out,
        messages: total,
        problems,
        checked: Checked::default(),
    })
}

/// Room for the structure to land somewhere else than it was measured: every map-slot
/// group it could have to step over, and the most a block can waste stepping over one.
fn slack(bytes: u64) -> u64 {
    let sections = bytes / (AMAP_EVERY - MAP_SLOTS * PAGE) + 2;
    // Plus a block for the store, which gains a few characters of name in each part.
    bytes + sections * (MAP_SLOTS * PAGE + MAX_DATA as u64 + 16) + 2 * MAX_DATA as u64
}

/// The most the two B-trees can take for this many nodes and blocks, map slots included.
fn trees(nodes: u64, blocks: u64) -> u64 {
    // Entries a 488-byte page holds: NBTENTRY 32, BBTENTRY 24, BTENTRY 24.
    fn pages(n: u64, per_leaf: u64) -> u64 {
        let mut level = n.div_ceil(per_leaf).max(1);
        let mut total = level;
        while level > 1 {
            level = level.div_ceil(20);
            total += level;
        }
        total
    }
    let p = pages(nodes, 15) + pages(blocks, 20);
    // Each page aligns to 512, and may have to skip one map-slot group.
    p * PAGE + (p * PAGE / AMAP_EVERY + 2) * MAP_SLOTS * PAGE + PAGE
}

fn nbt_entry(n: &Node, data: u64, sub: u64) -> Vec<u8> {
    // NBTENTRY: the id, what holds its data, what holds its subnodes, and its parent.
    let mut e = vec![0u8; NBTENTRY];
    put64(&mut e, 0, n.nid as u64);
    put64(&mut e, 8, data);
    put64(&mut e, 16, sub);
    put32(&mut e, 24, n.nid_parent);
    e
}

/// The folder a contents table belongs to: the same index, with the folder's type.
fn owner(table: u32) -> u32 {
    let t = (table & 0x1F) as u8;
    let folder = if t == NID_TYPE_SEARCH_CONTENTS {
        NID_TYPE_SEARCH_FOLDER
    } else {
        NID_TYPE_FOLDER
    };
    (table & !0x1F) | folder as u32
}

/// Whether a row in a contents table belongs in this part. Rows for anything that is not
/// a message are kept as they are: there are none in a healthy file, and a split is no
/// place to start deciding what an unknown row is for.
fn keeps(members: &HashSet<u32>, row: u32) -> bool {
    (row & 0x1F) as u8 != NID_TYPE_MESSAGE || members.contains(&row)
}

/// Write everything that is not a message into a part: tables cut down to its members,
/// folder counts set to match, and the store made its own.
#[allow(clippy::too_many_arguments)] // one part's worth of everything
fn write_structure(
    pst: &mut Pst,
    nodes: &[Node],
    structure: &[(Node, Loaded)],
    members: &HashSet<u32>,
    unread: &HashMap<u32, bool>,
    label: &str,
    o: &mut Out,
    nbt: &mut Vec<(u64, Vec<u8>)>,
    problems: &mut Vec<String>,
) -> Result<(), String> {
    // Contents tables first, because what they keep is what every count is made of.
    let mut built: BTreeMap<u32, Loaded> = BTreeMap::new();
    let mut counts: HashMap<u32, (i32, i32)> = HashMap::new();
    for (n, l) in structure {
        let t = n.nid_type();
        if t != NID_TYPE_CONTENTS && t != NID_TYPE_SEARCH_CONTENTS {
            continue;
        }
        // A folder's own contents table has to be cut down or the part would list mail it
        // does not hold, so one that is not a table at all is a stop. A search node that is
        // not a table is something else Outlook keeps under that type; see `is_table`.
        if t == NID_TYPE_SEARCH_CONTENTS && !is_table(l) {
            continue;
        }
        let (table, kept) = edit_table(l, |row| keeps(members, row), |_, _| {}).map_err(|e| {
            format!(
                "the contents table of folder 0x{:X} could not be read, so it cannot be \
                     cut down to one part's messages: {e}. Run --rebuild to a new file and \
                     split that.",
                owner(n.nid)
            )
        })?;
        let unread_rows = kept
            .iter()
            .filter(|r| unread.get(r).copied().unwrap_or(false))
            .count();
        counts.insert(owner(n.nid), (kept.len() as i32, unread_rows as i32));
        built.insert(n.nid, table);
    }

    for (n, l) in structure {
        if built.contains_key(&n.nid) {
            continue;
        }
        let what = format!("node 0x{:X}", n.nid);
        let t = n.nid_type();
        let edited = if n.nid == NID_MESSAGE_STORE {
            match store(pst, nodes, l, label) {
                Ok(s) => Some(s),
                Err(e) => {
                    problems.push(format!(
                        "the message store was copied unchanged, so every part has the same \
                         identity and Outlook may refuse to open two of them at once: {e}"
                    ));
                    None
                }
            }
        } else if t == NID_TYPE_HIERARCHY && is_table(l) {
            // A hierarchy table lists the folders under one folder, each with its counts.
            // Every folder is in every part, so no row goes; only the counts change.
            Some(
                edit_table(
                    l,
                    |_| true,
                    |row, cells| {
                        if let Some((all, unread)) = counts.get(&row) {
                            cells.set_i32(PID_CONTENT_COUNT, *all);
                            cells.set_i32(PID_UNREAD_COUNT, *unread);
                        }
                    },
                )
                .map(|(t, _)| t)
                .map_err(|e| format!("{what}, a hierarchy table, could not be edited: {e}"))?,
            )
        } else if t == NID_TYPE_FOLDER || t == NID_TYPE_SEARCH_FOLDER {
            match counts.get(&n.nid) {
                Some((all, unread)) => Some(
                    edit_pc(l, &[(PID_CONTENT_COUNT, *all), (PID_UNREAD_COUNT, *unread)])
                        .map_err(|e| format!("{what}, a folder, could not be edited: {e}"))?,
                ),
                None => None,
            }
        } else {
            None
        };
        let (data, sub) = o.put(edited.as_ref().unwrap_or(l))?;
        nbt.push((n.nid as u64, nbt_entry(n, data, sub)));
    }
    for (n, _) in structure {
        if let Some(t) = built.get(&n.nid) {
            let (data, sub) = o.put(t)?;
            nbt.push((n.nid as u64, nbt_entry(n, data, sub)));
        }
    }
    Ok(())
}

/// The message store, given an identity of its own.
///
/// Every part would otherwise carry the source's record key, which is how Outlook tells
/// one store from another; two files claiming to be the same store is the kind of thing it
/// handles by refusing the second. So each part gets a key of its own, the entry ids that
/// embed the key are rewritten to match, and the display name says which part it is.
fn store(pst: &mut Pst, nodes: &[Node], l: &Loaded, label: &str) -> Result<Loaded, String> {
    let mut props = raw_props(&Heap::new(l.data.clone(), false)?)?;
    if pst.is_ost && !pst.is_ansi() {
        ost_store_fixes(pst, nodes, &mut props)?;
    }
    let old = match props.get(&PID_RECORD_KEY) {
        Some((_, Hnid::Heap(k))) if k.len() == 16 => k.clone(),
        _ => return Err("it has no record key".into()),
    };
    let mut key = old.clone();
    let tag = crc32(&[&old[..], label.as_bytes()].concat()).to_le_bytes();
    for (i, b) in tag.iter().enumerate() {
        key[12 + i] ^= b | 1; // `| 1`: never the identity, whatever the checksum comes to
    }

    for (_, v) in props.values_mut() {
        if let Hnid::Heap(b) = v {
            // An entry id: four flag bytes, the store's record key, and a node id.
            if b.len() >= 20 && b[4..20] == old[..] {
                b[4..20].copy_from_slice(&key);
            }
        }
    }
    props.insert(PID_RECORD_KEY, (0x0102, Hnid::Heap(key)));

    // The suffix is appended to the name's own bytes, never to a decoding of them: an
    // ANSI name is in a code page, and round-tripping it through text would turn every
    // character outside ASCII into a question mark. Labels are digits, dashes and letters.
    let suffix = format!(" ({label})");
    let utf16 = |t: &str| -> Vec<u8> { t.encode_utf16().flat_map(|c| c.to_le_bytes()).collect() };
    let renamed = match props.get(&PID_DISPLAY_NAME) {
        Some((0x001F, Hnid::Heap(b))) => Some((0x001F, [&b[..], &utf16(&suffix)].concat())),
        Some((0x001E, Hnid::Heap(b))) => {
            // A PtypString8 may carry its terminating zero; the suffix goes before it.
            let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
            Some((0x001E, [&b[..end], suffix.as_bytes()].concat()))
        }
        Some(_) => None,
        None => Some((0x001F, utf16(&format!("Personal Folders{suffix}")))),
    };
    if let Some((ptype, bytes)) = renamed {
        props.insert(PID_DISPLAY_NAME, (ptype, Hnid::Heap(bytes)));
    }

    pc(&props, l.subs.clone())
}

/// A heap opened for editing: each block as its header and its allocations.
///
/// The point of holding it this way is that a heap id is a block number and an
/// allocation number, nothing more. Shrink or empty any allocation, write the block out
/// again with the rest closed up behind it, and every heap id anywhere still names what it
/// named. Nothing is ever made bigger, so a block can never outgrow itself.
struct HeapEdit {
    /// Each block: the header before its first allocation, the allocations, and whether
    /// its page map sat on an even offset — kept, so a block is never made a byte longer
    /// than it was by padding it did not have.
    blocks: Vec<(Vec<u8>, Vec<Vec<u8>>, bool)>,
    /// Where each block's page map was. Every block of a stream but the last is full, so
    /// on those the map stays put and the room that was freed goes before it.
    maps: Vec<usize>,
}

impl HeapEdit {
    fn parse(blocks: &[Vec<u8>]) -> Result<HeapEdit, String> {
        let first = blocks.first().ok_or("the node has no data")?;
        if first.len() < 12 || first[2] != HN_SIGNATURE {
            return Err("its data is not a heap".into());
        }
        let mut out = Vec::with_capacity(blocks.len());
        let mut maps = Vec::with_capacity(blocks.len());
        for (i, b) in blocks.iter().enumerate() {
            let at = |o: usize| -> Result<usize, String> {
                b.get(o..o + 2)
                    .map(|x| u16::from_le_bytes([x[0], x[1]]) as usize)
                    .ok_or_else(|| format!("heap block {i} is cut short"))
            };
            let map = at(0)?;
            let count = at(map)?;
            let offs: Vec<usize> = (0..=count)
                .map(|k| at(map + 4 + k * 2))
                .collect::<Result<_, _>>()?;
            // The first block opens with a 12-byte HNHDR, every other with at least the
            // 2-byte HNPAGEHDR. An allocation inside either is a damaged heap, and editing
            // one would write over the header that says where its own map is.
            let least = if i == 0 { 12 } else { 2 };
            if offs[0] < least || offs.windows(2).any(|w| w[0] > w[1]) || offs[count] > map {
                return Err(format!("heap block {i}'s page map does not add up"));
            }
            let head = b[..offs[0]].to_vec();
            let allocs = offs.windows(2).map(|w| b[w[0]..w[1]].to_vec()).collect();
            out.push((head, allocs, map % 2 == 0));
            maps.push(map);
        }
        Ok(HeapEdit { blocks: out, maps })
    }

    fn user_root(&self) -> u32 {
        let h = &self.blocks[0].0;
        u32::from_le_bytes([h[4], h[5], h[6], h[7]])
    }

    fn slot(&mut self, hid: u32) -> Result<&mut Vec<u8>, String> {
        if hid & 0x1F != 0 || hid == 0 {
            return Err(format!("0x{hid:08X} is not a heap id"));
        }
        let (block, index) = ((hid >> 16) as usize, ((hid >> 5) & 0x7FF) as usize);
        self.blocks
            .get_mut(block)
            .and_then(|(_, a, _)| a.get_mut(index.wrapping_sub(1)))
            .ok_or_else(|| format!("heap id 0x{hid:08X} names nothing"))
    }

    fn get(&mut self, hid: u32) -> Result<Vec<u8>, String> {
        self.slot(hid).map(|s| s.clone())
    }

    fn set(&mut self, hid: u32, bytes: Vec<u8>) -> Result<(), String> {
        let s = self.slot(hid)?;
        if bytes.len() > s.len() {
            return Err(format!(
                "heap id 0x{hid:08X} would grow from {} to {} bytes",
                s.len(),
                bytes.len()
            ));
        }
        *s = bytes;
        Ok(())
    }

    /// An allocation of nothing is a free one: MS-PST 2.3.1.5 counts them in `cFree`.
    fn free(&mut self, hid: u32) -> Result<(), String> {
        self.set(hid, Vec::new())
    }

    fn write(&self) -> Vec<Vec<u8>> {
        self.blocks
            .iter()
            .enumerate()
            .map(|(i, (head, allocs, even))| {
                let mut b = head.clone();
                let mut offs = vec![b.len() as u16];
                for a in allocs {
                    b.extend_from_slice(a);
                    offs.push(b.len() as u16);
                }
                if *even && b.len() % 2 == 1 {
                    b.push(0);
                }
                if i + 1 < self.blocks.len() {
                    b.resize(self.maps[i], 0);
                }
                let map = b.len() as u16;
                b[0..2].copy_from_slice(&map.to_le_bytes());
                b.extend_from_slice(&(allocs.len() as u16).to_le_bytes());
                let free = allocs.iter().filter(|a| a.is_empty()).count() as u16;
                b.extend_from_slice(&free.to_le_bytes());
                for o in offs {
                    b.extend_from_slice(&o.to_le_bytes());
                }
                b
            })
            .collect()
    }
}

/// A B-tree-on-heap's header: key width, entry width, levels above the leaves, root.
fn bth_header(h: &[u8]) -> Result<(usize, usize, u8, u32), String> {
    if h.len() < 8 || h[0] != BTH_SIGNATURE {
        return Err("not a B-tree on the heap".into());
    }
    Ok((
        h[1] as usize,
        h[2] as usize,
        h[3],
        u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
    ))
}

/// A property context with some inline 32-bit values replaced. A property it does not
/// already have is left absent: this corrects counts, it does not invent them.
fn edit_pc(l: &Loaded, set: &[(u16, i32)]) -> Result<Loaded, String> {
    let mut heap = HeapEdit::parse(&l.data)?;
    let (key, ent, levels, root) = bth_header(&heap.get(heap.user_root())?)?;
    if key != 2 || ent != 6 {
        return Err("its property tree is not the shape a property context has".into());
    }
    let mut stack = vec![(root, levels)];
    while let Some((hid, level)) = stack.pop() {
        if hid == 0 {
            continue;
        }
        let mut data = heap.get(hid)?;
        if level > 0 {
            for e in data.chunks_exact(key + 4) {
                stack.push((u32::from_le_bytes([e[2], e[3], e[4], e[5]]), level - 1));
            }
            continue;
        }
        for r in data.as_chunks_mut::<8>().0 {
            let (id, ptype) = (
                u16::from_le_bytes([r[0], r[1]]),
                u16::from_le_bytes([r[2], r[3]]),
            );
            if let Some((_, v)) = set.iter().find(|(p, _)| *p == id) {
                if ptype == 0x0003 {
                    r[4..8].copy_from_slice(&v.to_le_bytes());
                }
            }
        }
        heap.set(hid, data)?;
    }
    Ok(Loaded {
        data: heap.write(),
        subs: l.subs.clone(),
    })
}

/// One row's cells, for the hierarchy table edit to change a count in.
struct Cells<'a> {
    row: &'a mut [u8],
    cols: &'a [(u16, u16, usize, usize, usize)],
    ceb: usize,
}

impl Cells<'_> {
    fn set_i32(&mut self, prop: u16, v: i32) {
        if let Some(&(_, _, ib, _, bit)) = self
            .cols
            .iter()
            .find(|(p, t, _, cb, _)| *p == prop && *t == 0x0003 && *cb == 4)
        {
            if ib + 4 <= self.row.len() && self.ceb + bit / 8 < self.row.len() {
                self.row[ib..ib + 4].copy_from_slice(&v.to_le_bytes());
                self.row[self.ceb + bit / 8] |= 0x80 >> (bit % 8);
            }
        }
    }
}

/// A table context with some rows taken out and the rest optionally edited.
///
/// Returns the new node, and the ids of the rows it kept, in order. What it changes, and
/// nothing else:
///
/// - the row matrix: kept rows, in their original order, closed up;
/// - the row index, a B-tree from row id to row number, with the gone rows out of it and
///   the rest renumbered;
/// - the heap allocations and subnodes that only the gone rows' cells pointed at, freed,
///   so a part does not carry the subject lines of mail that is in another part.
///
/// The column layout, every surviving cell and every heap id are untouched.
fn edit_table(
    l: &Loaded,
    keep: impl Fn(u32) -> bool,
    mut patch: impl FnMut(u32, &mut Cells),
) -> Result<(Loaded, Vec<u32>), String> {
    let mut heap = HeapEdit::parse(&l.data)?;
    let root = heap.user_root();
    let mut info = heap.get(root)?;
    if info.len() < 22 || info[0] != TC_SIGNATURE {
        return Err("its data is not a table".into());
    }
    let ncols = info[1] as usize;
    let ceb = u16::from_le_bytes([info[6], info[7]]) as usize;
    let width = u16::from_le_bytes([info[8], info[9]]) as usize;
    let row_index = u32::from_le_bytes([info[10], info[11], info[12], info[13]]);
    let hnid_rows = u32::from_le_bytes([info[14], info[15], info[16], info[17]]);
    if info.len() < 22 + ncols * 8 || width == 0 || ceb > width || width > MAX_DATA {
        return Err("its header does not describe a table that fits".into());
    }
    // (property, type, offset in the row, width, existence bit)
    let cols: Vec<(u16, u16, usize, usize, usize)> = (0..ncols)
        .map(|i| {
            let d = &info[22 + i * 8..30 + i * 8];
            let tag = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
            (
                (tag >> 16) as u16,
                tag as u16,
                u16::from_le_bytes([d[4], d[5]]) as usize,
                d[6] as usize,
                d[7] as usize,
            )
        })
        .collect();

    // The rows, wherever they are: one heap allocation for a small table, a subnode's
    // blocks for a big one. A row never straddles two blocks.
    let mut subs = l.subs.clone();
    let in_heap = hnid_rows != 0 && hnid_rows & 0x1F == 0;
    let chunks: Vec<Vec<u8>> = if hnid_rows == 0 {
        Vec::new()
    } else if in_heap {
        vec![heap.get(hnid_rows)?]
    } else {
        subs.iter()
            .find(|(nid, _)| *nid == hnid_rows)
            .map(|(_, s)| s.data.clone())
            .ok_or_else(|| format!("its rows are in subnode 0x{hnid_rows:X}, which is not there"))?
    };
    let mut kept: Vec<Vec<u8>> = Vec::new();
    let mut gone: Vec<Vec<u8>> = Vec::new();
    for c in &chunks {
        for r in c.chunks_exact(width) {
            let id = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
            if keep(id) {
                let mut r = r.to_vec();
                patch(
                    id,
                    &mut Cells {
                        row: &mut r,
                        cols: &cols,
                        ceb,
                    },
                );
                kept.push(r);
            } else {
                gone.push(r.to_vec());
            }
        }
    }
    let ids: Vec<u32> = kept
        .iter()
        .map(|r| u32::from_le_bytes([r[0], r[1], r[2], r[3]]))
        .collect();

    // Whatever only the gone rows pointed at goes with them. Anything a kept row also
    // points at stays, which in a file Outlook wrote is never the case, and in a damaged
    // one is the difference between tidying up and breaking a row that survived.
    if !gone.is_empty() {
        let refs = |rows: &[Vec<u8>]| -> HashSet<u32> {
            let mut out = HashSet::new();
            for r in rows {
                for &(_, ptype, ib, cb, bit) in &cols {
                    let set = r
                        .get(ceb + bit / 8)
                        .is_some_and(|b| b & (0x80 >> (bit % 8)) != 0);
                    if set && points_out(ptype) && cb == 4 && ib + 4 <= r.len() {
                        let v = u32::from_le_bytes([r[ib], r[ib + 1], r[ib + 2], r[ib + 3]]);
                        if v != 0 {
                            out.insert(v);
                        }
                    }
                }
            }
            out
        };
        let live = refs(&kept);
        let structural: HashSet<u32> = [root, row_index, hnid_rows].into_iter().collect();
        for v in refs(&gone) {
            if live.contains(&v) || structural.contains(&v) {
                continue;
            }
            if v & 0x1F == 0 {
                // A cell naming an allocation that is not there is damage in a row that is
                // leaving anyway; the reader shrugs at it, so the split does too.
                let _ = heap.free(v);
            } else {
                subs.retain(|(nid, _)| *nid != v);
            }
        }
    }

    // The row matrix, closed up.
    let new_rows = if kept.is_empty() {
        if in_heap {
            heap.free(hnid_rows)?;
        } else if hnid_rows != 0 {
            subs.retain(|(nid, _)| *nid != hnid_rows);
        }
        0
    } else if in_heap {
        heap.set(hnid_rows, kept.concat())?;
        hnid_rows
    } else {
        // As many whole rows as fit in a block, and every block but the last filled out
        // to the full size, so a reader working out where row n is by arithmetic finds it.
        let per = MAX_DATA / width;
        let mut blocks: Vec<Vec<u8>> = kept.chunks(per).map(|c| c.concat()).collect();
        let last = blocks.len() - 1;
        for b in &mut blocks[..last] {
            b.resize(MAX_DATA, 0);
        }
        let s = subs
            .iter_mut()
            .find(|(nid, _)| *nid == hnid_rows)
            .expect("found above");
        s.1.data = blocks;
        hnid_rows
    };

    // The row index, renumbered. Each leaf keeps its own surviving records; a leaf left
    // with none is freed and its parent's entry for it dropped, and every parent's key
    // for a child becomes that child's new first key.
    let mut new_index = row_index;
    if row_index != 0 {
        let position: HashMap<u32, u32> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i as u32))
            .collect();
        let (key, ent, levels, bth_root) = bth_header(&heap.get(row_index)?)?;
        if key != 4 || !(ent == 2 || ent == 4) {
            return Err("its row index is not keyed by row id".into());
        }
        let first = filter_bth(&mut heap, bth_root, levels, key, ent, &position)?;
        let mut h = heap.get(row_index)?;
        if first.is_none() {
            // Nothing left: an empty tree, as an empty folder has.
            h[3] = 0;
            h[4..8].copy_from_slice(&0u32.to_le_bytes());
        }
        heap.set(row_index, h)?;
        new_index = row_index;
    }

    put32(&mut info, 10, new_index);
    put32(&mut info, 14, new_rows);
    heap.set(root, info)?;
    Ok((
        Loaded {
            data: heap.write(),
            subs,
        },
        ids,
    ))
}

/// Filter one subtree of a row index, bottom up. Returns its new first key, or `None` if
/// nothing in it survived — in which case its allocation has been freed.
fn filter_bth(
    heap: &mut HeapEdit,
    hid: u32,
    level: u8,
    key: usize,
    ent: usize,
    position: &HashMap<u32, u32>,
) -> Result<Option<u32>, String> {
    if hid == 0 {
        return Ok(None);
    }
    let data = heap.get(hid)?;
    let mut out = Vec::with_capacity(data.len());
    if level == 0 {
        for r in data.chunks_exact(key + ent) {
            let id = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
            if let Some(i) = position.get(&id) {
                out.extend_from_slice(&r[..key]);
                out.extend_from_slice(&i.to_le_bytes()[..ent]);
            }
        }
    } else {
        for e in data.chunks_exact(key + 4) {
            let child = u32::from_le_bytes([e[key], e[key + 1], e[key + 2], e[key + 3]]);
            if let Some(k) = filter_bth(heap, child, level - 1, key, ent, position)? {
                out.extend_from_slice(&k.to_le_bytes());
                out.extend_from_slice(&child.to_le_bytes());
            }
        }
    }
    if out.is_empty() {
        heap.free(hid)?;
        return Ok(None);
    }
    let first = u32::from_le_bytes([out[0], out[1], out[2], out[3]]);
    heap.set(hid, out)?;
    Ok(Some(first))
}

/// Read every part back and hold it against the source.
///
/// Opens each part fresh, from disk, as anything else would. Fails on the first sign of a
/// part that does not check out against its own checksums, and collects every other
/// discrepancy rather than stopping, so that one run says everything that is wrong:
///
/// - every message in the source is in exactly one part — not none, not two;
/// - each one is identical there: the same data, the same subnodes, the same bytes in each;
/// - every non-message node in the source is in every part, but for any in `left_out`
///   because they could not be read, which the split has already reported;
/// - no contents table in any part lists a message that part does not hold, and each one
///   lists exactly the rows the source's did for the messages that part does hold;
/// - each folder's own count of its contents agrees with its table.
pub fn check(
    src: &mut Pst,
    src_nodes: &[Node],
    parts: &[Part],
    left_out: &HashSet<u32>,
    on: crate::Progress,
) -> Result<Checked, Vec<String>> {
    let mut errors = Vec::new();
    let source_msgs: BTreeSet<u32> = src_nodes
        .iter()
        .filter(|n| n.nid_type() == NID_TYPE_MESSAGE)
        .map(|n| n.nid)
        .collect();
    let by_nid: HashMap<u32, Node> = src_nodes.iter().map(|n| (n.nid, *n)).collect();
    let structure: BTreeSet<u32> = src_nodes
        .iter()
        .filter(|n| n.nid_type() != NID_TYPE_MESSAGE && !left_out.contains(&n.nid))
        .map(|n| n.nid)
        .collect();

    // The source's own contents tables, once: what each folder listed.
    let mut source_rows: HashMap<u32, BTreeSet<u32>> = HashMap::new();
    for n in src_nodes
        .iter()
        .filter(|n| matches!(n.nid_type(), NID_TYPE_CONTENTS | NID_TYPE_SEARCH_CONTENTS))
    {
        if let Ok(tc) = read_tc(src, n.bid_data, n.bid_sub) {
            source_rows.insert(n.nid, tc.rows.iter().map(|r| r.id).collect());
        }
    }

    let mut seen: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut tables = 0;
    let total = source_msgs.len() as u64;
    let mut done = 0;
    for (i, part) in parts.iter().enumerate() {
        let name = &part.path;
        let mut p = match Pst::open(name) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("{name} does not open: {e}"));
                continue;
            }
        };
        let nodes = p.nodes();
        // The maps go out marked invalid on purpose and a reader is right to say so.
        // Anything else is a structure this wrote that does not check out.
        for w in p.warnings.iter().filter(|w| !w.contains("allocation map")) {
            errors.push(format!("{name}: {w}"));
        }
        let here: BTreeSet<u32> = nodes
            .iter()
            .filter(|n| n.nid_type() == NID_TYPE_MESSAGE)
            .map(|n| n.nid)
            .collect();
        if here.len() != part.messages {
            errors.push(format!(
                "{name} holds {} messages and was written with {}",
                here.len(),
                part.messages
            ));
        }
        let have: HashMap<u32, Node> = nodes.iter().map(|n| (n.nid, *n)).collect();
        for s in &structure {
            if !have.contains_key(s) {
                errors.push(format!("{name} is missing node 0x{s:X}"));
            }
        }

        for n in nodes.iter().filter(|n| n.nid_type() == NID_TYPE_MESSAGE) {
            seen.entry(n.nid).or_default().push(i);
            done += 1;
            on(done, total);
            let Some(s) = by_nid.get(&n.nid).copied() else {
                errors.push(format!(
                    "{name} holds message 0x{:X}, which the source does not",
                    n.nid
                ));
                continue;
            };
            if s.nid_parent != n.nid_parent {
                errors.push(format!("{name}: message 0x{:X} moved folder", n.nid));
            }
            // Whatever a repack costs has been reported by the split already.
            let a = load(src, &s, &mut Vec::new());
            let b = load(&mut p, n, &mut Vec::new());
            match (a, b) {
                (Ok(a), Ok(b)) => {
                    if let Some(d) = differs(&a, &b) {
                        errors.push(format!(
                            "{name}: message 0x{:X} differs from the source: {d}",
                            n.nid
                        ));
                    }
                }
                (_, Err(e)) => errors.push(format!(
                    "{name}: message 0x{:X} does not read back: {e}",
                    n.nid
                )),
                (Err(e), _) => errors.push(format!(
                    "message 0x{:X} no longer reads from the source: {e}",
                    n.nid
                )),
            }
        }

        // Every table, against what the source listed and what this part holds.
        for n in nodes
            .iter()
            .filter(|n| matches!(n.nid_type(), NID_TYPE_CONTENTS | NID_TYPE_SEARCH_CONTENTS))
        {
            let rows: BTreeSet<u32> = match read_tc(&mut p, n.bid_data, n.bid_sub) {
                Ok(tc) => tc.rows.iter().map(|r| r.id).collect(),
                // Not a table in the source either, so it was copied as it was.
                Err(_) if !source_rows.contains_key(&n.nid) => continue,
                Err(e) => {
                    errors.push(format!("{name}: table 0x{:X} does not read: {e}", n.nid));
                    continue;
                }
            };
            for r in &rows {
                if (r & 0x1F) as u8 == NID_TYPE_MESSAGE && !here.contains(r) {
                    errors.push(format!(
                        "{name}: table 0x{:X} lists message 0x{r:X}, which is not in this part",
                        n.nid
                    ));
                }
            }
            if let Some(src_rows) = source_rows.get(&n.nid) {
                let want: BTreeSet<u32> = src_rows
                    .iter()
                    .copied()
                    .filter(|r| (r & 0x1F) as u8 != NID_TYPE_MESSAGE || here.contains(r))
                    .collect();
                if want != rows {
                    errors.push(format!(
                        "{name}: table 0x{:X} lists {} rows where the source's, cut to this part, \
                         lists {}",
                        n.nid,
                        rows.len(),
                        want.len()
                    ));
                }
            }
            let folder = owner(n.nid);
            if let Some(f) = have.get(&folder) {
                if let Ok(pc) = read_node_pc(&mut p, f) {
                    if let Some(c) = pc.int(PID_CONTENT_COUNT) {
                        if c != rows.len() as i64 {
                            errors.push(format!(
                                "{name}: folder 0x{folder:X} counts {c} messages and its table \
                                 lists {}",
                                rows.len()
                            ));
                        }
                    }
                }
            }
            tables += 1;
        }
    }

    for m in &source_msgs {
        match seen.get(m).map(Vec::len) {
            None => errors.push(format!("message 0x{m:X} is in none of the parts")),
            Some(1) => {}
            Some(k) => errors.push(format!("message 0x{m:X} is in {k} parts")),
        }
    }

    if errors.is_empty() {
        Ok(Checked {
            messages: source_msgs.len(),
            tables,
        })
    } else {
        Err(errors)
    }
}

/// Where two loaded nodes differ, if they do. Compared as bytes rather than block by
/// block, because a conversion from an OST is allowed to divide a block too big for a PST
/// — and says so when it does.
fn differs(a: &Loaded, b: &Loaded) -> Option<String> {
    if a.data.concat() != b.data.concat() {
        return Some("its data".into());
    }
    let ia: Vec<u32> = a.subs.iter().map(|(k, _)| *k).collect();
    let ib: Vec<u32> = b.subs.iter().map(|(k, _)| *k).collect();
    if ia != ib {
        return Some("its subnodes".into());
    }
    for ((k, x), (_, y)) in a.subs.iter().zip(&b.subs) {
        if let Some(d) = differs(x, y) {
            return Some(format!("subnode 0x{k:X}: {d}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_the_way_people_write_them() {
        assert_eq!(parse_size("2GB"), Some(2 << 30));
        assert_eq!(parse_size("1.5 GB"), Some(3 << 29));
        assert_eq!(parse_size("500mb"), Some(500 << 20));
        assert_eq!(parse_size("700M"), Some(700 << 20));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("lots"), None);
        assert_eq!(parse_size("2 parsecs"), None);
        assert_eq!(parse_size("0"), None);
    }

    #[test]
    fn periods_and_dates() {
        assert_eq!(parse_period("year"), Ok(Period::Year));
        assert_eq!(parse_period("Quarter"), Ok(Period::Quarter));
        assert!(parse_period("2019-02-30").is_err(), "no such day");
        assert!(parse_period("someday").is_err());

        // A cut date goes back through the reader's own calendar to the same day.
        let ft = parse_date("2019-03-01").unwrap();
        assert_eq!(&crate::ltp::filetime(ft)[..16], "2019-03-01 00:00");
        assert_eq!(
            &crate::ltp::filetime(parse_date("2000-02-29").unwrap())[..10],
            "2000-02-29"
        );

        let day = |s: &str| parse_date(s).unwrap() + 36_000_000_000; // an hour in
        assert_eq!(period_of(&Period::Year, day("2019-12-31")).1, "2019");
        assert_eq!(period_of(&Period::Quarter, day("2019-04-01")).1, "2019-Q2");
        assert_eq!(period_of(&Period::Month, day("2019-04-01")).1, "2019-04");
        assert_eq!(period_of(&Period::Month, 0).1, "undated");

        let cuts = parse_period("2021-01-01, 2019-01-01").unwrap();
        assert_eq!(period_of(&cuts, day("2018-06-01")).1, "before-2019-01-01");
        assert_eq!(
            period_of(&cuts, parse_date("2019-01-01").unwrap()).1,
            "2019-01-01-to-2021-01-01"
        );
        assert_eq!(period_of(&cuts, day("2030-01-01")).1, "from-2021-01-01");
        // Periods sort in time order, and undated after all of them.
        assert!(
            period_of(&Period::Month, day("2019-12-01")).0
                < period_of(&Period::Month, day("2020-01-01")).0
        );
        assert!(period_of(&Period::Year, day("9999-01-01")).0 < period_of(&Period::Year, 0).0);
    }

    // A synthetic table, built allocation by allocation, so the cases no fixture has can
    // be driven: rows out in a subnode across several blocks, a row index with a level
    // above its leaves, and a leaf left with nothing in it.
    const W: usize = 16; // row: id, a 4-byte count, a string's heap id, a 4-byte bitmap
    const COL_STR: u16 = 0x0037; // PidTagSubject, PtypString

    struct Synth {
        heap: Vec<Vec<u8>>,
        subs: Vec<(u32, Loaded)>,
    }

    /// `n` rows with ids 0x24, 0x44, ... (message nids), each with a subject string in
    /// the heap. Rows go in a subnode if `big`, and the row index is split into leaves of
    /// `per_leaf` records under one intermediate level.
    fn synth(n: u32, big: bool, per_leaf: usize) -> Synth {
        let id = |i: u32| ((i + 1) << 5) | NID_TYPE_MESSAGE as u32;
        let hid = |index: usize| (index as u32) << 5;
        // Allocation order: 1 TCINFO, 2 BTH header, 3.. leaves, then the intermediate,
        // then the strings, then (small table) the rows.
        let leaves: Vec<Vec<u8>> = (0..n)
            .collect::<Vec<_>>()
            .chunks(per_leaf)
            .map(|c| {
                c.iter()
                    .flat_map(|i| [id(*i).to_le_bytes(), i.to_le_bytes()].concat())
                    .collect()
            })
            .collect();
        let first_leaf = 3;
        let inter = first_leaf + leaves.len();
        let first_str = inter + 1;
        let rows_at = first_str + n as usize;

        let mut rows = Vec::new();
        for i in 0..n {
            let mut r = vec![0u8; W];
            r[0..4].copy_from_slice(&id(i).to_le_bytes());
            r[4..8].copy_from_slice(&(i * 10).to_le_bytes());
            r[8..12].copy_from_slice(&hid(first_str + i as usize).to_le_bytes());
            r[12] = 0b1110_0000; // id, count and subject all set
            rows.push(r);
        }
        let rows_nid = 0x1A1u32 | 0x1F; // a subnode id: low bits not zero

        let mut info = vec![0u8; 22];
        info[0] = TC_SIGNATURE;
        info[1] = 3;
        info[2..4].copy_from_slice(&12u16.to_le_bytes());
        info[4..6].copy_from_slice(&12u16.to_le_bytes());
        info[6..8].copy_from_slice(&12u16.to_le_bytes()); // bitmap starts at 12
        info[8..10].copy_from_slice(&(W as u16).to_le_bytes());
        info[10..14].copy_from_slice(&hid(2).to_le_bytes());
        let hnid_rows = if big { rows_nid } else { hid(rows_at) };
        info[14..18].copy_from_slice(&hnid_rows.to_le_bytes());
        for (tag, ib, bit) in [
            (0x67F2_0003u32, 0u16, 0u8),
            (0x3602_0003, 4, 1),
            (((COL_STR as u32) << 16) | 0x001F, 8, 2),
        ] {
            info.extend_from_slice(&tag.to_le_bytes());
            info.extend_from_slice(&ib.to_le_bytes());
            info.push(4);
            info.push(bit);
        }

        let mut bth = vec![BTH_SIGNATURE, 4, 4, 1];
        bth.extend_from_slice(&hid(inter).to_le_bytes());
        let intermediate: Vec<u8> = leaves
            .iter()
            .enumerate()
            .flat_map(|(k, l)| {
                [l[0..4].to_vec(), hid(first_leaf + k).to_le_bytes().to_vec()].concat()
            })
            .collect();

        let mut allocs = vec![info, bth];
        allocs.extend(leaves);
        allocs.push(intermediate);
        for i in 0..n {
            allocs.push(
                format!("subject {i}")
                    .encode_utf16()
                    .flat_map(|c| c.to_le_bytes())
                    .collect(),
            );
        }
        if !big {
            allocs.push(rows.concat());
        }
        let mut head = vec![0u8; 12];
        head[2] = HN_SIGNATURE;
        head[3] = TC_SIGNATURE;
        head[4..8].copy_from_slice(&hid(1).to_le_bytes());
        let heap = HeapEdit {
            blocks: vec![(head, allocs, true)],
            maps: vec![0], // one block, which is the last
        }
        .write();

        let subs = if big {
            let per = MAX_DATA / W;
            let mut blocks: Vec<Vec<u8>> = rows.chunks(per).map(|c| c.concat()).collect();
            let last = blocks.len() - 1;
            for b in &mut blocks[..last] {
                b.resize(MAX_DATA, 0);
            }
            vec![(
                rows_nid,
                Loaded {
                    data: blocks,
                    subs: Vec::new(),
                },
            )]
        } else {
            Vec::new()
        };
        Synth { heap, subs }
    }

    /// Read a table back with the reader the rest of pstfree uses, not this module's
    /// editor: every row, and the row index as id -> row number.
    #[allow(clippy::type_complexity)] // rows, then the index
    fn read_back(l: &Loaded) -> (Vec<(u32, u32, String)>, Vec<(u32, u32)>) {
        let heap = Heap::new(l.data.clone(), false).expect("still a heap");
        let info = heap.item(heap.user_root).expect("TCINFO").to_vec();
        let width = u16::from_le_bytes([info[8], info[9]]) as usize;
        let index = u32::from_le_bytes([info[10], info[11], info[12], info[13]]);
        let hnid = u32::from_le_bytes([info[14], info[15], info[16], info[17]]);
        let blocks = if hnid == 0 {
            Vec::new()
        } else if hnid & 0x1F == 0 {
            vec![heap.item(hnid).unwrap().to_vec()]
        } else {
            l.subs
                .iter()
                .find(|(k, _)| *k == hnid)
                .expect("row subnode")
                .1
                .data
                .clone()
        };
        let mut rows = Vec::new();
        for b in &blocks {
            for r in b.chunks_exact(width).take(b.len() / width) {
                let s = heap
                    .item(u32::from_le_bytes([r[8], r[9], r[10], r[11]]))
                    .unwrap();
                let units: Vec<u16> = s
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                rows.push((
                    u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
                    u32::from_le_bytes([r[4], r[5], r[6], r[7]]),
                    String::from_utf16_lossy(&units),
                ));
            }
        }
        // The row index, walked through the reader's own allocation lookup.
        let h = heap.item(index).unwrap().to_vec();
        let (levels, root) = (h[3], u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        let mut tree = Vec::new();
        let mut stack = vec![(root, levels)];
        while let Some((hid, level)) = stack.pop() {
            if hid == 0 {
                continue;
            }
            let d = heap.item(hid).expect("every index allocation resolves");
            assert!(!d.is_empty(), "the index names a freed allocation");
            for e in d.as_chunks::<8>().0 {
                let (k, v) = (
                    u32::from_le_bytes([e[0], e[1], e[2], e[3]]),
                    u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
                );
                if level == 0 {
                    tree.push((k, v));
                } else {
                    // An intermediate key is the first key of the child it names.
                    let c = heap.item(v).unwrap();
                    assert_eq!(&c[0..4], &k.to_le_bytes(), "a stale key above a leaf");
                    stack.push((v, level - 1));
                }
            }
        }
        tree.sort();
        (rows, tree)
    }

    fn check_table(l: &Loaded, want: &[u32]) {
        let (rows, index) = read_back(l);
        let ids: Vec<u32> = rows.iter().map(|r| r.0).collect();
        assert_eq!(ids, want, "the rows kept, in their original order");
        for (id, count, subject) in &rows {
            let i = (id >> 5) - 1;
            assert_eq!(*count, i * 10, "row 0x{id:X} kept its own cells");
            assert_eq!(
                subject,
                &format!("subject {i}"),
                "row 0x{id:X} kept its string"
            );
        }
        assert_eq!(index.len(), want.len(), "one index entry a row");
        for (id, at) in index {
            assert_eq!(
                rows[at as usize].0, id,
                "the index sends 0x{id:X} to the wrong row"
            );
        }
    }

    #[test]
    fn a_small_table_keeps_its_rows_in_the_heap_and_frees_the_rest() {
        let s = synth(9, false, 4);
        let l = Loaded {
            data: s.heap,
            subs: s.subs,
        };
        check_table(&l, &(0..9).map(|i| ((i + 1) << 5) | 4).collect::<Vec<_>>());

        let keep: Vec<u32> = [1u32, 4, 5, 8].iter().map(|i| ((i + 1) << 5) | 4).collect();
        let (out, ids) = edit_table(&l, |r| keep.contains(&r), |_, _| {}).unwrap();
        assert_eq!(ids, keep);
        check_table(&out, &keep);

        // The subject lines of the rows that went are gone from the heap, not just
        // unreferenced: a part should not carry another part's subject lines.
        let all = out.data.concat();
        let has = |t: &str| {
            let n: Vec<u8> = t.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            all.windows(n.len()).any(|w| w == n.as_slice())
        };
        assert!(has("subject 4") && has("subject 8"));
        assert!(
            !has("subject 0") && !has("subject 7"),
            "a dropped row's string survived"
        );
        assert!(
            out.data[0].len() < l.data[0].len(),
            "the heap block should have shrunk"
        );
    }

    #[test]
    fn a_big_table_spread_over_blocks_with_a_two_level_index() {
        // 1200 rows of 16 bytes is three blocks of rows, and leaves of 100 records make
        // twelve leaves under one intermediate level.
        let s = synth(1200, true, 100);
        let l = Loaded {
            data: s.heap,
            subs: s.subs,
        };
        assert_eq!(
            l.subs[0].1.data.len(),
            3,
            "the rows should span three blocks"
        );
        let all: Vec<u32> = (0..1200).map(|i| ((i + 1) << 5) | 4).collect();
        check_table(&l, &all);

        // Keep every third row, but none at all from the second leaf (rows 100..200), so
        // that leaf has to be freed and the intermediate level has to lose its entry.
        let keep: Vec<u32> = (0..1200u32)
            .filter(|i| i % 3 == 0 && !(100..200).contains(i))
            .map(|i| ((i + 1) << 5) | 4)
            .collect();
        let (out, ids) = edit_table(&l, |r| keep.contains(&r), |_, _| {}).unwrap();
        assert_eq!(ids, keep);
        check_table(&out, &keep);
        let blocks = &out.subs[0].1.data;
        assert_eq!(blocks.len(), 1, "367 rows fit one block");

        // And across a block boundary: keep enough rows to need two blocks.
        let keep: Vec<u32> = (0..1200u32)
            .filter(|i| i % 2 == 0)
            .map(|i| ((i + 1) << 5) | 4)
            .collect();
        let (out, _) = edit_table(&l, |r| keep.contains(&r), |_, _| {}).unwrap();
        check_table(&out, &keep);
        let blocks = &out.subs[0].1.data;
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0].len(),
            MAX_DATA,
            "every block but the last is filled out"
        );
    }

    #[test]
    fn a_table_left_with_nothing_is_an_empty_table() {
        for big in [false, true] {
            let s = synth(30, big, 8);
            let l = Loaded {
                data: s.heap,
                subs: s.subs,
            };
            let (out, ids) = edit_table(&l, |_| false, |_, _| {}).unwrap();
            assert!(ids.is_empty());
            check_table(&out, &[]);
            assert!(out.subs.is_empty(), "the row subnode should be gone");
        }
    }

    #[test]
    fn a_damaged_heap_is_an_error_not_a_crash() {
        let s = synth(5, false, 8);
        // The page map claims the first allocation starts inside the 12-byte header.
        let mut bad = s.heap.clone();
        let map = u16::from_le_bytes([bad[0][0], bad[0][1]]) as usize;
        bad[0][map + 4..map + 6].copy_from_slice(&4u16.to_le_bytes());
        let l = Loaded {
            data: bad,
            subs: Vec::new(),
        };
        assert!(edit_table(&l, |_| false, |_, _| {}).is_err());
        // And a heap block of two bytes, which used to panic on the way out.
        let l = Loaded {
            data: vec![vec![0, 0]],
            subs: Vec::new(),
        };
        assert!(edit_table(&l, |_| false, |_, _| {}).is_err());
    }

    #[test]
    fn a_leaving_row_that_points_at_nothing_does_not_stop_the_split() {
        let s = synth(6, false, 8);
        let mut heap = HeapEdit::parse(&s.heap).unwrap();
        // The rows are the last allocation. Point row 2's subject at a heap id that
        // names nothing.
        let rows_hid = (heap.blocks[0].1.len() as u32) << 5;
        let mut rows = heap.get(rows_hid).unwrap();
        rows[2 * W + 8..2 * W + 12].copy_from_slice(&(0x7F0u32 << 5).to_le_bytes());
        heap.set(rows_hid, rows).unwrap();
        let l = Loaded {
            data: heap.write(),
            subs: Vec::new(),
        };
        let gone = (3 << 5) | 4; // row 2
        let keep: Vec<u32> = (0..6u32)
            .map(|i| ((i + 1) << 5) | 4)
            .filter(|r| *r != gone)
            .collect();
        let (out, ids) = edit_table(&l, |r| r != gone, |_, _| {}).expect("should not stop");
        assert_eq!(ids, keep);
        check_table(&out, &keep);
    }

    #[test]
    fn a_hierarchy_edit_changes_counts_and_nothing_else() {
        let s = synth(5, false, 8);
        let l = Loaded {
            data: s.heap,
            subs: s.subs,
        };
        let target = (3 << 5) | 4;
        let (out, ids) = edit_table(
            &l,
            |_| true,
            |row, cells| {
                if row == target {
                    cells.set_i32(PID_CONTENT_COUNT, 777);
                }
            },
        )
        .unwrap();
        assert_eq!(ids.len(), 5);
        let (rows, _) = read_back(&out);
        for (id, count, _) in rows {
            let i = (id >> 5) - 1;
            assert_eq!(count, if id == target { 777 } else { i * 10 });
        }
    }

    /// Everything about the end-to-end promise, on the fixtures: every message in one part,
    /// identical; tables cut to match; the source byte for byte as it was; and no part
    /// claiming to be the same store as another.
    fn split_fixture(src: &str, plan: Plan, dir: &str) -> Option<Split> {
        if !std::path::Path::new(src).exists() {
            eprintln!("skipping: run tests/fetch-fixtures.ps1");
            return None;
        }
        let before = std::fs::read(src).unwrap();
        let out = std::env::temp_dir().join(dir);
        let _ = std::fs::remove_dir_all(&out);
        let mut pst = Pst::open(src).unwrap();
        let nodes = pst.nodes();
        let r = split(
            &mut pst,
            &nodes,
            src,
            out.to_str().unwrap(),
            &plan,
            &mut |_| {},
        )
        .expect("the split should work and check out");
        drop(pst);
        assert_eq!(std::fs::read(src).unwrap(), before, "the source changed");

        let messages = nodes
            .iter()
            .filter(|n| n.nid_type() == NID_TYPE_MESSAGE)
            .count();
        assert_eq!(r.messages, messages);
        assert_eq!(r.checked.messages, messages);
        assert_eq!(r.parts.iter().map(|p| p.messages).sum::<usize>(), messages);

        // Each part a store of its own: a different record key from the source and from
        // every other part, and a name that says which part it is.
        let key = |path: &str| {
            let mut p = Pst::open(path).unwrap();
            let n = p
                .nodes()
                .into_iter()
                .find(|n| n.nid == NID_MESSAGE_STORE)
                .unwrap();
            let pc = read_node_pc(&mut p, &n).unwrap();
            let k = match pc.props.get(&PID_RECORD_KEY) {
                Some(crate::ltp::Value::Bytes(b)) => b.clone(),
                other => panic!("record key is {other:?}"),
            };
            (k, pc.str(PID_DISPLAY_NAME).unwrap_or("").to_string())
        };
        let mut keys = vec![key(src).0];
        for p in &r.parts {
            let (k, name) = key(&p.path);
            assert!(!keys.contains(&k), "{} shares a record key", p.path);
            assert!(name.ends_with(&format!("({})", p.label)), "{name:?}");
            keys.push(k);
        }
        let _ = std::fs::remove_dir_all(&out);
        Some(r)
    }

    #[test]
    fn a_pst_splits_by_year() {
        let Some(r) = split_fixture(
            "tests/data/dist-list.pst",
            Plan {
                max_bytes: None,
                by: Some(Period::Year),
            },
            "pstfree-split-year",
        ) else {
            return;
        };
        let labels: Vec<&str> = r.parts.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["2014", "2016"]);
        assert_eq!(
            r.parts.iter().map(|p| p.messages).collect::<Vec<_>>(),
            [3, 1]
        );
    }

    #[test]
    fn a_pst_splits_by_size_and_every_part_fits() {
        let cap = 271_360; // one AMap section, the smallest a PST can be
        let Some(r) = split_fixture(
            "tests/data/dist-list.pst",
            Plan {
                max_bytes: Some(cap),
                by: None,
            },
            "pstfree-split-size",
        ) else {
            return;
        };
        // More than one part needs more mail than this has: tests/big_heaps.rs does that.
        for p in &r.parts {
            assert!(p.bytes <= cap, "{} is {} bytes", p.path, p.bytes);
        }
    }

    #[test]
    fn a_cap_smaller_than_the_folders_is_refused_up_front() {
        let src = "tests/data/dist-list.pst";
        if !std::path::Path::new(src).exists() {
            eprintln!("skipping: run tests/fetch-fixtures.ps1");
            return;
        }
        // Folders that do not exist yet: a failed run takes all of them back.
        let top = std::env::temp_dir().join("pstfree-split-tiny");
        let _ = std::fs::remove_dir_all(&top);
        let out = top.join("a").join("b");
        let mut pst = Pst::open(src).unwrap();
        let nodes = pst.nodes();
        let plan = Plan {
            max_bytes: Some(20 * 1024),
            by: None,
        };
        let e = split(
            &mut pst,
            &nodes,
            src,
            out.to_str().unwrap(),
            &plan,
            &mut |_| {},
        )
        .err()
        .expect("a 20KB cap cannot hold the folders");
        assert!(e.contains("bigger --max-size"), "{e}");
        assert!(!top.exists(), "nothing left behind, not even the folders");
    }

    /// A node that cannot be read is reported and left out, and the check accounts for it
    /// rather than failing every split of a file with one bad node in it.
    #[test]
    fn an_unreadable_node_is_left_out_and_said_so() {
        let src = "tests/data/dist-list.pst";
        if !std::path::Path::new(src).exists() {
            eprintln!("skipping: run tests/fetch-fixtures.ps1");
            return;
        }
        let mut pst = Pst::open(src).unwrap();
        let nodes = pst.nodes();
        let blocks = pst.blocks();
        // An associated (hidden) message: structure, in every part, and nothing else
        // depends on it. Damage the id in its data block's trailer, so it will not read.
        let victim = nodes
            .iter()
            .find(|n| n.nid_type() == 0x08 && n.bid_data != 0)
            .copied()
            .expect("the fixture has associated messages");
        let b = blocks
            .iter()
            .find(|b| b.bid & !1 == victim.bid_data & !1)
            .unwrap();
        let span = (b.cb as u64 + 16).div_ceil(64) * 64;
        let mut bytes = std::fs::read(src).unwrap();
        let at = (b.ib + span - 8) as usize;
        bytes[at..at + 8].copy_from_slice(&0xDEADu64.to_le_bytes());

        let dir = std::env::temp_dir().join("pstfree-split-damaged");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("damaged.pst");
        std::fs::write(&copy, &bytes).unwrap();
        let copy = copy.to_str().unwrap();
        let mut pst = Pst::open(copy).unwrap();
        let nodes = pst.nodes();
        let out = dir.join("parts");
        let plan = Plan {
            max_bytes: None,
            by: Some(Period::Year),
        };
        let r = split(
            &mut pst,
            &nodes,
            copy,
            out.to_str().unwrap(),
            &plan,
            &mut |_| {},
        )
        .expect("one unreadable hidden message should not stop the split");
        assert_eq!(r.left_out, vec![victim.nid]);
        assert!(r
            .problems
            .iter()
            .any(|p| p.contains(&format!("0x{:X}", victim.nid))));
        assert_eq!(
            r.checked.messages, r.messages,
            "every message still checked"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_ost_splits_into_psts() {
        let Some(r) = split_fixture(
            "tests/data/example-2013.ost",
            Plan {
                max_bytes: None,
                by: Some(Period::Month),
            },
            "pstfree-split-ost",
        ) else {
            return;
        };
        assert_eq!(r.parts.len(), 2);
        assert!(r.problems.is_empty(), "{:?}", r.problems);
    }

    /// Nothing that is already there is ever written over, and a split that stops part
    /// way takes back only what it made.
    #[test]
    fn a_split_never_writes_over_anything() {
        let src = "tests/data/dist-list.pst";
        if !std::path::Path::new(src).exists() {
            eprintln!("skipping: run tests/fetch-fixtures.ps1");
            return;
        }
        let out = std::env::temp_dir().join("pstfree-split-nooverwrite");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        // The second part's name, already taken by something precious.
        let taken = out.join("dist-list-2016.pst");
        std::fs::write(&taken, b"somebody else's file").unwrap();

        let mut pst = Pst::open(src).unwrap();
        let nodes = pst.nodes();
        let plan = Plan {
            max_bytes: None,
            by: Some(Period::Year),
        };
        let e = split(
            &mut pst,
            &nodes,
            src,
            out.to_str().unwrap(),
            &plan,
            &mut |_| {},
        )
        .err()
        .expect("the split should stop rather than overwrite");
        assert!(e.contains("dist-list-2016.pst"), "{e}");
        assert_eq!(std::fs::read(&taken).unwrap(), b"somebody else's file");
        assert!(
            !out.join("dist-list-2014.pst").exists(),
            "the part it did write should be taken back"
        );

        // And the source itself as the output folder: every part name differs from the
        // source's, and the source survives whole.
        let before = std::fs::read(src).unwrap();
        let tmp_src = out.join("mailbox.pst");
        std::fs::copy(src, &tmp_src).unwrap();
        let tmp_src = tmp_src.to_str().unwrap();
        let mut pst = Pst::open(tmp_src).unwrap();
        let r = split(
            &mut pst,
            &nodes,
            tmp_src,
            out.to_str().unwrap(),
            &plan,
            &mut |_| {},
        )
        .unwrap();
        assert!(r.parts.iter().all(|p| p.path != tmp_src));
        assert_eq!(std::fs::read(tmp_src).unwrap(), before);
        let _ = std::fs::remove_dir_all(&out);
    }
}
