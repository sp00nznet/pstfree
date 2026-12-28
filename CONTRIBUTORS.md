# Contributors

Thank you to everyone who has contributed code, fixes, testing, or a hard-won debugging
insight. This file is the canonical record of who did what; the release notes tell the
story version by version, but credit lives here. The projects and published work pstfree
builds on are credited in the README's [Credits](README.md#credits).

Reporting a bug counts. There is no copy of Outlook behind this project, so what Outlook
makes of its output is known only because people tried it and wrote down what happened.

If you've contributed and aren't listed (or a line is wrong), open a PR against this file.
We want every name right.

---

## Maintainer

### Ned Heller ([@sp00nznet](https://github.com/sp00nznet))
Project creator and maintainer. The node database, heap and table readers, recovery and
repair, the OST and ANSI converters, export, and the window.

---

## Contributors

### Siame Rafiq ([@siame](https://github.com/siame))
**Splitting a PST** ([#2](https://github.com/sp00nznet/pstfree/pull/2), v0.6.0): the whole
of `--split`, by size, by date, or both, written to get a very large archive into Google
Workspace after Google's own importer gave up on its size, and used for exactly that. Every
part is a whole mailbox with its own identity; every message goes into exactly one, byte for
byte; and each folder's contents table is cut down in place so every surviving reference
still points where it did. A size cap is measured by running the real writer with its
output switched off, so it is a cap and not an estimate. The source is only ever read, no
part can land on top of an existing file, and every part is read back against the source
before the split says it worked. Came with its tests and
[docs/splitting.md](docs/splitting.md). The converter's writer was reworked to be shared
along the way, and the heap fix in the same release is built on that.

---

## Issue reports and testing

### SovereignJPC ([@SovereignJPC](https://github.com/SovereignJPC))
**The first conversions opened in Outlook**
([#1](https://github.com/sp00nznet/pstfree/issues/1)): recovered a customer's deleted mail
from an OST with pstfree, then traced why Outlook disliked the result with SCANPST, MFCMAPI
and PstPassword. Found that the converted store carried a password nobody had set
(`0x67FF` as -1) and pointed Outlook at an empty mailbox, and proved the second fix by hand
before it was written. Both were fixed in v0.5.1, which they then tested against the same
OST and confirmed, down to the property.

**Heaps too big for a PST** (same issue, fixed in v0.6.0): two more OSTs, both ending in
SCANPST's fatal `80040900`, with the full SCANPST logs, a third file that worked as a
control, and a pointer to oversized heaps being re-paged as the place to look. That was the
place. Also suggested `--convert`, and an export of everything from the File menu.

**Most of v0.7.0** (same issue): the menu of exports under the toolbar button and keeping
empty folders in an `.eml` export were both their suggestions. Their SCANPST logs are what
showed the cost of blank allocation maps, and named the five columns every converted folder
was missing.

### Ganesh8787 ([@Ganesh8787](https://github.com/Ganesh8787))
**The same fatal `80040900`, independently**
([#3](https://github.com/sp00nznet/pstfree/issues/3), fixed in v0.6.0): from an OST of
their own, with the three SCANPST errors that mattered. A second mailbox failing the same
way is what showed this was not one odd file.
