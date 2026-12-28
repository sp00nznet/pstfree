# Splitting a PST

`pstfree big.pst --split <folder> --max-size 2GB`, `--by year`, or both.

"PST Splitter" is another one of the things the payware sells. People need it because
something has a limit: an import that refuses files over a certain size, a quota, an
archive policy of one file a year, or a 50GB PST that Outlook now takes minutes to open.

```
pstfree.exe archive.pst --split parts --max-size 2GB          parts of at most 2GB each
pstfree.exe archive.pst --split parts --by year               one file a year
pstfree.exe archive.pst --split parts --by quarter            2019-Q1, 2019-Q2, ...
pstfree.exe archive.pst --split parts --by month              2019-01, 2019-02, ...
pstfree.exe archive.pst --split parts --by 2018-01-01,2022-01-01
                                                              before, between, from
pstfree.exe archive.pst --split parts --by year --max-size 2GB
                                                              a file a year, and any year
                                                              over 2GB cut again by size
```

Sizes are binary, as Windows and Outlook count them: `2GB` is 2 × 1024³ bytes. A size cap
is a cap on the file as it sits on disk, not an estimate. Every message is measured
exactly before it is written, by running the writer with its output switched off. A
part only goes over the cap when it holds one message that is bigger than the cap on its
own. A message cannot be divided, so it gets a part to itself, and pstfree says so.

## Where the parts go, and what they are called

The parts go into the folder named after `--split`. It is created if it is not there,
parents and all, and nothing outside it is written. Each part is named after the source
file, with its extension swapped for `.pst`, and then what it holds:

| split by | `archive.pst` becomes |
|---|---|
| `--max-size 2GB` | `archive-001.pst`, `archive-002.pst`, ... |
| `--by year` | `archive-2019.pst`, `archive-2020.pst`, ... |
| `--by quarter` | `archive-2019-Q1.pst`, `archive-2019-Q2.pst`, ... |
| `--by month` | `archive-2019-01.pst`, `archive-2019-02.pst`, ... |
| `--by 2018-01-01,2022-01-01` | `archive-before-2018-01-01.pst`, `archive-2018-01-01-to-2022-01-01.pst`, `archive-from-2022-01-01.pst` |
| `--by year --max-size 2GB` | `archive-2019-001.pst`, `archive-2019-002.pst`, `archive-2020-001.pst`, ... |

Mail with no date at all goes in `archive-undated.pst` when splitting by date (and
`archive-undated-001.pst` with a size as well). With a size alone, it comes last, after
the dated mail, in the ordinary numbered parts. Only periods that have mail in them get a file. When a size is given,
every part is numbered, even a period that fits in one file. That way the name of every
part is known before it is written, and none has to be renamed afterwards, which would be
one more chance to write over something. An `.ost` comes out the same way:
`mailbox.ost` becomes `mailbox-001.pst`.

Inside Outlook, each part's mailbox is called what the source's was, with the part added:
"Personal Folders (2019)", "Personal Folders (part 2)", "Personal Folders (2019 part 1)".

## As it runs

A split of a big mailbox is three long jobs in a row, and each one gets its own line on
the screen. As with every other long job in pstfree, nothing is shown for the first two
seconds, so a quick split prints only its result:

```
  reading dates: 50000 of 50000 (100%)
  wrote archive-2019.pst: 18211 message(s), 1.9 GB
  wrote archive-2020.pst: 20040 message(s), 2.0 GB
  split: 47118 of 50000 (94%)
```

1. **Reading dates**: every message's date and read flag, before anything is written,
   because the date decides which part a message goes into.
2. **Writing**, counted in messages across all the parts. Each part gets a line as it is
   finished and closed, so a split stopped halfway shows how far it got.
3. **Checked**: every part read back and compared with the source, message by message
   (see below). This takes about as long as the writing.

Progress goes to stderr, and the table of parts and the result of the check go to stdout,
so redirecting the output captures only the result.

## The original is never changed

This is the promise everything else here sits behind, so here is exactly how it is kept:

- **The source is only ever opened for reading.** This holds for every pstfree command,
  and split is no exception.
- **No part can land on top of anything.** Every part is created with `create_new`, which
  refuses any name that already exists. The source always exists, so no path, link or
  second name for the same folder can make a part overwrite it. A second run into the same
  folder stops at the first name already taken.
- **It is checked anyway.** The source's size and modification time are taken before the
  split and compared after it. If they ever differed, the split would fail and say so.
- **A split that fails takes back only what it made.** Every part written by a run that
  stops partway, or that does not pass the check below, is deleted. Files that were
  already in the folder are never touched.

## What goes into a part

A part is a whole mailbox. These go into **every** part, because a part without them is
not a PST anyone can open:

- the message store
- every folder, including the empty ones
- the hidden (associated) messages that hold views, rules and forms
- the named-property map

These are structure, not mail.

The **mail** is what gets divided: messages, calendar items, contacts, tasks, notes and
drafts. Each one goes into exactly one part, copied byte for byte: its properties, its
body, its recipients, its attachments and any messages embedded in it.

The date a message is filed under is when it arrived. If it has no arrival time, pstfree
uses when it was sent, then when it was created, then when it last changed. Dates are UTC.
Anything with none of those goes in an `undated` part. Within a size split, parts are
filled oldest first, so each part covers a stretch of time rather than a scatter of it.

## The one thing that has to change

Outlook does not show a folder by looking for the messages in it. It shows the folder's
**contents table**, which has one row per message. If a part kept the source's tables, it
would list every message in the mailbox, and most of them would fail to open.

So each part gets its contents tables cut down to the rows of the messages that part
holds. Each folder's own count of its contents, and its unread count, are set to match,
both on the folder and in its parent's list of subfolders.

This is done without rebuilding the table. A table lives in a heap, and everything in a
heap points at everything else by block number and allocation number (MS-PST 2.3.1.1).
The edit works allocation by allocation:

- The row matrix is closed up around the rows that went.
- The row index (the B-tree from row id to row number) has the departed rows taken out and
  the rest renumbered.
- The heap allocations and subnodes that only the departed rows pointed at are freed.

Nothing is ever made bigger, and every heap id in every remaining row still names what it
named. A part also does not carry the subject lines of mail that is in some other part.

Each part's message store gets **an identity of its own**. Every part would otherwise
carry the source's record key, which is how Outlook tells one store from another. Two
files claiming to be the same store is something Outlook deals with by refusing the
second. So each part gets a new key, the store's entry ids that embed the key are
rewritten to match, and the store's display name gets the part's label added
("Personal Folders (2019)"), so the parts can be told apart when several are open at once.

## From the window

**File → Split into smaller .pst files**, or the arrow on the Export button: one file a year,
quarter or month, or under 2, 5, 10, 20 or 45 GB each. It is the same split with the same
check. Any other size, exact dates, or a period and a size together are on the command line.

## The check

When the parts are written, every one is opened again from disk and held against the
source. The split only reports success if all of these hold:

- Every part opens, and nothing in it fails its own checksum.
- **Every message in the source is in exactly one part.** A message in none, or in two, is
  an error, not a statistic.
- Each message is **identical** to the source: the same data, the same subnodes, the same
  bytes in each.
- Every non-message node in the source is in every part.
- No contents table in any part lists a message that part does not hold. Each one lists
  exactly the rows the source's table did, for the messages that part does hold.
- Each folder's count of its contents agrees with its table.

If any of these fails, every part is deleted and the failures are listed. Since the source
was only ever read, it is exactly as it was.

## What is not claimed

- **No part has been opened in Outlook yet.** Each part is written by the same writer as
  the OST conversion, and that has been opened in Outlook for real. The table editing
  that is new here is checked by pstfree's own reader, and libpff reads a 3,000-message
  folder split in two as exactly the messages and properties the original had. Until
  Outlook has too, keep the original.
- **Outlook should open a part without SCANPST**, since v0.7.0: its allocation maps are
  valid. Nobody has tried it in Outlook yet.
- **A part is at least 265KB and grows 248KB at a time**, the stretch one allocation map
  covers. `--max-size` counts that, so a part never goes over.
- **Some things that remember a message across the whole mailbox are copied as they
  were:** the search-folder criteria and update queue, reminders, and Outlook's own views.
  A reminder or a search result for a message that is now in another part will not find
  it. Outlook rebuilds search folders on its own.
- **A folder's contents table has to be readable.** If one is damaged, the split stops and
  says which one, rather than writing parts that list mail they do not hold. Run
  `--rebuild` to a new file first and split that.
- **A part is always a Unicode PST**, whatever the source was. An OST or an Outlook 97–2002
  ANSI PST is converted on the way, exactly as `--rebuild` converts it.
