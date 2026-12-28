# OST to PST, and ANSI to Unicode

`pstfree file.ost --rebuild out.pst`, or **File → Repair to a new .pst** in the window.
The same command on an **ANSI PST** — Outlook 97 to 2002 — writes a modern Unicode one.

This is the third of the three things the payware sells, after "PST Repair" and "PST
Password Recovery", and it is the only one of them that involves real work. The password
is a CRC32. Repair is genuinely hard. Conversion is somewhere in between: entirely
ordinary, entirely documented, and a few hundred lines.

## Why it is not a copy

A repair copies blocks byte for byte and rebuilds only the index around them. That is why
it cannot corrupt a property — it never looks at one. A conversion cannot work that way,
because the two formats disagree about what a block is:

| | Outlook 2013+ OST | PST |
|---|---|---|
| page | 4096 bytes | 512 bytes |
| block data | up to about 64KB | **8176 bytes** |
| block contents | often zlib-compressed | never |
| page trailer | 24 bytes, 16-bit entry counts | 16 bytes, 8-bit counts |

So every block has to be decoded and inflated, and some of them are too big to be written
back out as they came. Nothing survives the trip unchanged except the bytes themselves.

## The ANSI case, which arrives here for a different reason

An ANSI PST has none of that problem — nothing in it is compressed and its blocks are
already small enough to fit. It cannot be copied either, for a reason that is almost the
opposite: every id and offset in it is **32 bits**, and both its trailers put the id
before the checksum rather than after it.

| | ANSI PST | Unicode PST |
|---|---|---|
| ids and offsets | 32-bit | 64-bit |
| header | 512 bytes, 40-byte ROOT | 564 bytes, 72-byte ROOT |
| header checksums | partial only | partial **and** full |
| block trailer | 12 bytes: cb, wSig, **bid, dwCRC** | 16 bytes: cb, wSig, **dwCRC, bid** |
| page trailer | 12 bytes, entry array to 496 | 16 bytes, entry array to 488 |
| NBTENTRY / BBTENTRY / BTENTRY | 16 / 12 / 12 bytes | 32 / 24 / 24 bytes |
| subnode block header | 4 bytes | 8 bytes (four of padding) |
| file size ceiling | **2GB** | none in practice |

A block copied across would carry a trailer no Unicode reader can parse, and an index
entry naming it would be half the width the page expects. So it takes the same door: the
*contents* of a data stream are the same bytes in both formats, and only the plumbing
around them has to be rewritten. That also lifts the 2GB ceiling, which is the other half
of why anybody wants this particular conversion — an archive that has been bumping against
it for twenty years stops doing so.

The trailer field order is the trap worth naming. Read an ANSI trailer with the Unicode
offsets and the checksum field holds the block id, so every block in the file reports as
damaged and nothing in the error says why. It is the sort of difference that makes a
reader look broken rather than unfinished.

## What it actually does

It rebuilds the file one level up from the blocks. For every node it takes the **data
stream** behind it — whatever chain of blocks and XBLOCKs the OST used — and lays that
stream out again the way a PST stores it: plain blocks, an XBLOCK over them when there is
more than one, an XXBLOCK over those when there are more than 1,021. Subnode trees are
rebuilt the same way and recursively, because an attachment is a subnode and an embedded
message is a subnode tree hanging off one.

Block ids are all new. Node ids, parents and local subnode ids are not: those are what the
mail is addressed by.

The output declares `NDB_CRYPT_NONE` and its blocks go out plain. Re-encoding them would
be work in exchange for nothing — the encoding is keyless and identical in every PST ever
written, which is the argument this whole project is built on.

## The one thing that makes it hard

**Block boundaries have to be preserved**, and that is not tidiness.

A heap-on-node is how every property context and every table is stored, and it addresses
its own allocations by *which block* they are in — the `hidBlockIndex` field of an HID,
MS-PST 2.3.1.1. Concatenating a stream and re-splitting it into neat 8176-byte pieces
would leave every one of those pointing somewhere else. The file would still open. It
would still parse. It would give back the wrong answers, which is worse than failing.

So a heap that already fits goes across byte for byte. One that does not is another matter.

An OST's heap pages are up to 65,512 bytes, so a folder with a few thousand messages has a
contents table in one or more pages eight times too big. Until v0.6.0 those were cut at
8176 and the cut was reported. That was honest and useless: every heap page starts with the
offset of its own allocation map, so each piece after the first began with whatever bytes
happened to be there. SCANPST said `bad ibHnpm`, then `80040900`, and gave up on the whole
file. Two people hit it ([#1](https://github.com/sp00nznet/pstfree/issues/1),
[#3](https://github.com/sp00nznet/pstfree/issues/3)).

Now such a heap is **taken apart and written again** (`src/repage.rs`): the properties, or
the columns, rows and row index, are read out, laid into 8K pages, and every reference
between them rewritten to match. A value over 3,580 bytes, which a PST's heap may not
hold, moves to a subnode. Two things next to the heap needed the same care:

- **A table's rows may not straddle two blocks.** 65,512 bytes of rows cut at 8176 do, so
  rows out in a subnode are re-packed by whole rows.
- **Heap ids are laid out differently in a 4K-page OST**: 14 bits of allocation index and 13
  of block number, against 11 and 16 everywhere else. MS-PST does not say so; libpff and
  XstReader agree on it. pstfree did not know until this was fixed, so it also could not
  *read* anything past the first page of a big heap in an OST.

If a heap is too damaged to take apart, it is still cut to fit, and still reported.

## The check

Reading back what you wrote proves nothing, so the reference implementation reads both
sides. libpff opens the source OST and the converted PST and every folder, every message
and every property on every message is compared, by id and by value:

```
OST to PST, judged by libpff on both sides

  source OST        |  46 folders, 3 message(s), 202 properties
  converted to PST  |  46 folders, 3 message(s), 202 properties

  Identical, id for id and byte for byte.
```

That runs in `tests\bakeoff.py`. A stricter version runs in `cargo test`, without libpff:
every node's data stream is compared **block for block** against the source, and every
subnode tree recursively — the same bytes in the same blocks in the same order, which is
the invariant the heap depends on and which a bytes-only comparison would sail straight
past.

No public OST has a folder big enough to need its table rebuilt, so `tests/big_heaps.rs`
makes one: 3,000 messages grafted onto the test OST, in the OST's own format. libpff reads
the source and the conversion as the same **3,003 messages and 201,437 properties**, and
cannot open that folder at all in what v0.5.1 wrote from the same file. The test also holds
the rebuilt heaps to the rules SCANPST named when it refused the old ones.

A second test drives the two levels no fixture reaches: a stream long enough to need an
XXBLOCK, which is what a 20MB attachment needs and nothing smaller does, and a node with
more subnodes than one SLBLOCK holds.

## What is not claimed

- **A converted file has been opened by Outlook once, by somebody else** — the reporter of
  [issue #1](https://github.com/sp00nznet/pstfree/issues/1), on a real customer's OST.
  That found two things libpff never could, because libpff does not care about either:
  the OST's store carries `PidTagPstPassword` as -1, which Outlook reads as a password,
  and it carries no `PidTagIpmSubTreeEntryId` at all, since Exchange supplies that at run
  time. So the store is now the one node rebuilt rather than copied — every property it
  had, plus the entry ids MS-PST 2.4.3.1 requires, pointing at `Root - Mailbox\IPM_SUBTREE`,
  its Deleted Items and `Root - Mailbox\Finder`, and a password of 0. The reporter proved
  the subtree fix by hand in MFCMAPI before this code existed, and then confirmed v0.5.1
  in Outlook: no password prompt, and straight into the recovered folders after SCANPST.
- **The rebuilt heaps have not been through SCANPST yet.** They follow its rules as its
  own messages state them, and libpff reads them. That is not the same as SCANPST saying so.
- **Outlook should no longer want SCANPST first.** Since v0.7.0 the allocation maps are
  filled in and marked valid ([how](repair.md#the-allocation-maps)). Nobody has opened one
  in Outlook yet.
- **Every contents table gains five columns.** An OST's have no replication columns
  (`0x0E30`, `0x0E33`, `0x0E34`, `0x0E3C`, `0x0E3D`) and SCANPST reported all five missing from
  every folder. They are added with no values in them, in the place Outlook puts them in the
  template table of a PST it wrote. Every cell that was there is still there.
- **An Outlook 97–2002 table gets its row index widened.** ANSI numbers rows in 2 bytes and
  Unicode in 4. Until v0.7.0 the index was copied as it was. pstfree and libpff both read a
  table without using it, so neither noticed; Outlook looks rows up by it.
- **An OST's sync-state nodes come across.** NID types `0x14`–`0x19` are the OST's record
  of its conversation with a server and are meaningless in a PST — 83 of the 308 nodes in
  the test file. They are kept, because throwing away what you do not understand is the
  wrong instinct in a recovery tool, and nothing so far suggests they do harm.
- **A pre-2013 OST is a different and much smaller case.** It is already laid out exactly
  as a PST is, and only its header says otherwise, so `--rebuild` copies the blocks as
  usual and rewrites the two header fields that name the file type. No sample of one has
  turned up to test it against.
