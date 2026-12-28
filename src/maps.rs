//! The allocation maps, and the header that vouches for them.
//!
//! A PST keeps a bitmap of itself: every 253,952 bytes there is a page (an AMap) with one
//! bit for each 64 bytes that follow, set where something lives. Outlook puts new mail
//! wherever a bit is clear. Until v0.7.0 a rebuild left these blank and marked them
//! invalid, which is legal and is also why Outlook called every rebuild "not closed
//! properly" and why SCANPST, finding no page or block "allocated in AMAP", threw out the
//! whole index and made its own.
//!
//! Marking them valid is a promise with mail behind it: a bit that is clear over a live
//! block is a block Outlook will write over. So the bits are set from the same list of
//! offsets the index is made of, and nothing else. The check on the arithmetic is Outlook
//! itself: run over a file it wrote, this has to give the maps it wrote (see the tests).
//!
//! Three older maps come with it. None has been used to find space since Outlook 2007
//! SP2, but MS-PST 2.2.2.7 still wants them present, at the right places, with checksums.
//! It gives the first position of each and only draws how often they recur; Microsoft's
//! own `pstsdk` has the numbers (`disk.h`: `second_fmap_page_location` 0x1F04800,
//! `second_fpmap_page_location` 0x7C004800, and the two intervals).

use crate::ndb::{crc32, OFF_RGB_FM, OFF_RGB_FP, OFF_RGNID};
use crate::repair::{
    put32, put64, AMAP_EVERY, AMAP_FIRST, BLOCK_ALIGN, OFF_BID_NEXT_B, OFF_BID_NEXT_P, PAGE,
};
use std::io::{Seek, SeekFrom, Write};

/// The part of a map page that is map: a page, less its 16-byte trailer.
const MAP: usize = 496;

const PTYPE_FMAP: u8 = 0x82;
const PTYPE_PMAP: u8 = 0x83;
const PTYPE_AMAP: u8 = 0x84;
const PTYPE_FPMAP: u8 = 0x85;

/// One byte an AMap, and the header's copy covers the first 128.
const FMAP_FIRST: u64 = 128;
const FMAP_EVERY: u64 = MAP as u64;
/// One bit a PMap, a PMap every eight AMaps, and the header's copy has 128 bytes of them.
const FPMAP_FIRST: u64 = 128 * 8 * 8;
const FPMAP_EVERY: u64 = MAP as u64 * 8 * 8;

/// Where a file whose last byte is at `next` has to end. A PST grows a whole AMap section
/// at a time (MS-PST 2.6.1.1.2), so that every byte of it is on some map.
pub(crate) fn file_end(next: u64) -> u64 {
    AMAP_FIRST + (next - AMAP_FIRST).div_ceil(AMAP_EVERY) * AMAP_EVERY
}

/// The map pages at the head of a section, in the order they sit there.
///
/// An FMap and an FPMap never meet: their sections differ modulo 496. So three slots are
/// the most any section uses, and the fourth that is kept clear is only ever free space.
fn pages(section: u64) -> Vec<u8> {
    let falls =
        |first: u64, every: u64| section >= first && (section - first).is_multiple_of(every);
    let mut p = vec![PTYPE_AMAP];
    if section.is_multiple_of(8) {
        p.push(PTYPE_PMAP);
    }
    if falls(FMAP_FIRST, FMAP_EVERY) {
        p.push(PTYPE_FMAP);
    }
    if falls(FPMAP_FIRST, FPMAP_EVERY) {
        p.push(PTYPE_FPMAP);
    }
    p
}

/// Every AMap in a file `eof` bytes long that holds these (offset, length) runs.
fn amaps(runs: impl Iterator<Item = (u64, u64)>, eof: u64) -> Vec<[u8; MAP]> {
    let sections = (eof - AMAP_FIRST) / AMAP_EVERY;
    let mut maps = vec![[0u8; MAP]; sections as usize];
    let own = (0..sections).map(|s| (AMAP_FIRST + s * AMAP_EVERY, pages(s).len() as u64 * PAGE));
    for (at, len) in own.chain(runs) {
        for slot in (at - AMAP_FIRST) / BLOCK_ALIGN..(at + len - AMAP_FIRST).div_ceil(BLOCK_ALIGN) {
            let (section, bit) = (slot / (MAP as u64 * 8), (slot % (MAP as u64 * 8)) as usize);
            maps[section as usize][bit / 8] |= 0x80 >> (bit % 8);
        }
    }
    maps
}

/// How many 64-byte slots are free in a section, and the longest run of them.
fn free(map: &[u8; MAP]) -> (u64, u64) {
    let (mut all, mut run, mut longest) = (0, 0, 0);
    for bit in 0..MAP * 8 {
        if map[bit / 8] & (0x80 >> (bit % 8)) == 0 {
            all += 1;
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    (all, longest)
}

/// What the finished file is made of, for [`seal`].
pub(crate) struct Laid<'a> {
    /// The (id, offset) of each tree's root page.
    pub(crate) nbt: (u64, u64),
    pub(crate) bbt: (u64, u64),
    pub(crate) next_bid: u64,
    pub(crate) eof: u64,
    pub(crate) nodes: &'a mut dyn Iterator<Item = u32>,
    /// Every block and index page, as (offset, bytes on disk).
    pub(crate) runs: &'a mut dyn Iterator<Item = (u64, u64)>,
}

/// Write the map pages into the slots left for them, then the header over the front.
///
/// Last, and in that order: until the header is there the file is not a PST at all, so
/// one that was interrupted cannot be mistaken for one that was finished. `header` comes
/// in as the source's, and everything a new file changes is changed here.
pub(crate) fn seal(
    f: &mut (impl Write + Seek),
    mut header: Vec<u8>,
    laid: Laid,
) -> std::io::Result<()> {
    let maps = amaps(laid.runs, laid.eof);
    let (mut total, mut density) = (0, Vec::with_capacity(maps.len()));
    for m in &maps {
        let (all, longest) = free(m);
        total += all * BLOCK_ALIGN;
        density.push(longest.min(255) as u8);
    }

    for (s, map) in maps.iter().enumerate() {
        for (slot, ptype) in pages(s as u64).into_iter().enumerate() {
            let at = AMAP_FIRST + s as u64 * AMAP_EVERY + slot as u64 * PAGE;
            let mut page = [0u8; PAGE as usize];
            match ptype {
                PTYPE_AMAP => page[..MAP].copy_from_slice(map),
                // The longest free run in each of the 496 sections from this one on.
                PTYPE_FMAP => {
                    let d = &density[s..density.len().min(s + MAP)];
                    page[..d.len()].copy_from_slice(d);
                }
                // These two only ever hand out pages set aside for an index in advance.
                // None are, and "none free" is every bit set.
                _ => page[..MAP].fill(0xFF),
            }
            // PAGETRAILER: the type twice, no signature on a map, the checksum, and an id
            // that for a map is its own offset. MS-PST 2.2.2.7.1.
            page[MAP] = ptype;
            page[MAP + 1] = ptype;
            let crc = crc32(&page[..MAP]);
            put32(&mut page, MAP + 4, crc);
            put64(&mut page, MAP + 8, at);
            f.seek(SeekFrom::Start(at))?;
            f.write_all(&page)?;
        }
    }

    let h = &mut header[..];
    put64(h, 184, laid.eof); // ibFileEof
    put64(h, 192, laid.eof - AMAP_EVERY); // ibAMapLast
    put64(h, 200, total); // cbAMapFree
    put64(h, 208, 0); // cbPMapFree
    put64(h, 216, laid.nbt.0); // BREFNBT
    put64(h, 224, laid.nbt.1);
    put64(h, 232, laid.bbt.0); // BREFBBT
    put64(h, 240, laid.bbt.1);
    h[248] = 2; // fAMapValid = VALID_AMAP2
    put64(h, OFF_BID_NEXT_P, laid.next_bid);
    put64(h, OFF_BID_NEXT_B, laid.next_bid);
    // The header's own FMap and FPMap. MS-PST says to fill both with 0xFF, but Outlook
    // fills the first with real densities, and zero past the end of the file.
    let first = density.len().min(128);
    h[OFF_RGB_FM..OFF_RGB_FM + 128].fill(0);
    h[OFF_RGB_FM..OFF_RGB_FM + first].copy_from_slice(&density[..first]);
    h[OFF_RGB_FP..OFF_RGB_FP + 128].fill(0xFF);
    // The highest index used of each node type, which is where Outlook starts numbering
    // new ones. A damaged header can be behind its own nodes, and with the maps now valid
    // nothing else is going to look before a new message takes an old one's id.
    for nid in laid.nodes {
        let at = OFF_RGNID + (nid & 0x1F) as usize * 4;
        let had = u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
        put32(h, at, had.max(nid >> 5));
    }
    // dwCRCPartial covers wMagicClient..+471 and dwCRCFull ..+516, so the full one takes
    // in bidNextB. Neither range includes either checksum.
    let partial = crc32(&h[8..8 + 471]);
    put32(h, 4, partial);
    let full = crc32(&h[8..8 + 516]);
    put32(h, 524, full);

    f.seek(SeekFrom::Start(0))?;
    f.write_all(&header)?;
    f.flush()
}

/// Hold a file's maps against its index: every map page where it belongs and sound, and
/// every bit saying what is really there. `pmap` allows for the pages Outlook sets aside
/// for its index in advance, which its AMap calls taken and its PMap calls free.
#[cfg(test)]
pub(crate) fn check(path: &str) {
    use crate::ndb::Pst;
    let file = std::fs::read(path).unwrap();
    let u64at = |o: usize| u64::from_le_bytes(file[o..o + 8].try_into().unwrap());
    let mut pst = Pst::open(path).unwrap();
    assert!(pst.warnings.is_empty(), "{path}: {:?}", pst.warnings);
    let eof = file.len() as u64;
    assert_eq!(
        (eof - AMAP_FIRST) % AMAP_EVERY,
        0,
        "{path}: part of a section"
    );
    assert_eq!((u64at(184), u64at(192)), (eof, eof - AMAP_EVERY), "{path}");
    assert_eq!(file[248], 2, "{path}: not marked valid");

    let runs = pst.runs();
    let mut total = 0;
    for (s, want) in amaps(runs.into_iter(), eof).iter().enumerate() {
        let head = AMAP_FIRST as usize + s * AMAP_EVERY as usize;
        for (slot, ptype) in pages(s as u64).into_iter().enumerate() {
            let at = head + slot * PAGE as usize;
            let p = &file[at..at + PAGE as usize];
            assert_eq!(
                p[MAP..MAP + 4],
                [ptype, ptype, 0, 0],
                "{path}: page at {at}"
            );
            let crc = u32::from_le_bytes(p[MAP + 4..MAP + 8].try_into().unwrap());
            assert_eq!(crc, crc32(&p[..MAP]), "{path}: checksum of page at {at}");
            assert_eq!(u64at(at + MAP + 8), at as u64, "{path}: id of page at {at}");
        }
        let got = &file[head..head + MAP];
        // A PMap byte is eight 512-byte pages, and an AMap byte is one of them.
        let pmap = &file[AMAP_FIRST as usize + s / 8 * 8 * AMAP_EVERY as usize + 512..][..MAP];
        for i in 0..MAP {
            let page = s % 8 * MAP + i;
            let set_aside = pmap[page / 8] & (0x80 >> (page % 8)) == 0;
            let want = if set_aside { 0xFF } else { want[i] };
            assert_eq!(got[i], want, "{path}: section {s}, page {i} of the AMap");
            total += got[i].count_zeros() as u64 * BLOCK_ALIGN;
        }
    }
    assert_eq!(u64at(200), total, "{path}: cbAMapFree");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one that matters: over files Outlook wrote, this arithmetic has to agree with
    /// Outlook's maps bit for bit. Everything else here is only consistent with itself.
    #[test]
    fn the_maps_outlook_wrote_are_the_maps_this_makes() {
        for f in ["dist-list.pst", "passworded.pst"] {
            let path = format!("tests/data/{f}");
            if std::path::Path::new(&path).exists() {
                check(&path);
            } else {
                eprintln!("skipping {f}: run tests/fetch-fixtures.ps1");
            }
        }
    }

    /// The offsets in Microsoft's `pstsdk`, disk.h, against the section arithmetic here.
    #[test]
    fn the_old_maps_recur_where_pstsdk_says() {
        let find = |ptype: u8, up_to: u64| -> Vec<u64> {
            (0..up_to)
                .filter_map(|s| {
                    let slot = pages(s).iter().position(|p| *p == ptype)?;
                    Some(AMAP_FIRST + s * AMAP_EVERY + slot as u64 * PAGE)
                })
                .collect()
        };
        assert_eq!(find(PTYPE_PMAP, 9), [0x4600, 0x4600 + AMAP_EVERY * 8]);
        let every = AMAP_EVERY * 496;
        assert_eq!(find(PTYPE_FMAP, 700), [0x1F0_4800, 0x1F0_4800 + every]);
        let every = AMAP_EVERY * 496 * 64;
        assert_eq!(
            find(PTYPE_FPMAP, 40_000),
            [0x7C00_4800, 0x7C00_4800 + every]
        );
        assert!((0..200_000).all(|s| pages(s).len() <= 3));
    }
}
