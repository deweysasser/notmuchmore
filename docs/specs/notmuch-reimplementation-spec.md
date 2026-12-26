# Notmuch Reimplementation Specification

- **Status:** approved 2026-12-23; D1 settled by benchmark the same day
- **Date:** 2026-12-23
- **Reference:** notmuch 0.40 documentation (2026-01-31); behavior observed on 0.38.3
- **Name:** `notmuchmore`

## 0. How to read this

### 0.1 Provenance

Each requirement has an ID and a source tag.

| Tag | Meaning |
|---|---|
| **[D]** | Stated in published documentation: man pages, API docs, release notes, `devel/schemata`, wiki |
| **[O]** | Observed by running the stock Ubuntu 0.38.3 binary against a synthetic corpus |
| **[R]** | Our recommendation or choice; not a claim about notmuch |
| **[U]** | Decided by the author |

MUST / SHOULD / MAY have their RFC 2119 meanings. [O] items were seen on one
version with a small corpus. Treat them as strong hints, and confirm edge cases
with the differential harness (§16).

### 0.2 Clean-room status

notmuch is GPLv3+. This document was written from documentation and black-box
observation. No implementation source (`.c`, `.cc`, `.py`, `.el`) was read. The
public header `notmuch.h` was read for its API documentation. To keep licensing
options open, implementers SHOULD NOT read notmuch source. **[R]**

### 0.3 Goals **[U]**

1. **Fewer bugs than notmuch.** §16.1 defines how that is checked.
2. **At least as fast as notmuch**, measured on the same machine and corpus
   (§16.2).

New features are not a goal. Where compatibility and correctness conflict,
correctness wins, and the difference is listed in §15.

### 0.4 Scope

| In scope | Out of scope |
|---|---|
| Indexer, query engine, threading, tags, CLI, structured output | Fetching mail (IMAP/POP), sending mail (SMTP) |
| Maildir flag sync, hooks, config, dump/restore, insert | Emacs, Vim and mutt front ends |
| PGP/MIME and S/MIME verify/decrypt (later milestone) | C ABI compatibility with `libnotmuch.so.5` |
| Library API for embedding | Python/Ruby bindings |
| | Multi-message mbox files |

`notmuch git` is specified briefly (§14) and is optional.

### 0.5 Compatibility targets

1. **CLI and structured output (JSON/sexp v1–v5): drop-in.** This is what lets
   existing front ends work unmodified. **[R]**
2. **Query language: compatible**, minus the listed quirks (§15). **[R]**
3. **Dump format: byte-compatible both ways.** This is the migration path. **[R]**
4. **Config file: readable as-is. [R]**
5. **On-disk index: not compatible. [U]** Migration is by dump and restore.

---

## 1. Concepts

- **File** — one RFC 5322 message in one file, under the mail root. The mail
  store is the source of truth. The program never deletes mail and never edits
  message content. Its only change to existing files is renaming them for
  maildir flag sync. **[D]**
- **Message** — the set of files sharing a Message-ID. Has tags, properties, one
  thread and a last-modified revision. **[D]**
- **Ghost message** — a Message-ID that was referenced but never seen. Has only
  an ID and a thread. Never appears in results or counts. **[D]**
- **Thread** — messages connected by references, including through ghosts. **[D]**
- **Tag** — a string on a message. Max 200 bytes. Must not be empty or start
  with `-` when added. Threads have no tags of their own. **[D]**
- **Property** — a (key, value) string pair on a message. Multi-valued. The key
  must not contain `=`. For programs, not users. **[D]**
- **Revision (lastmod)** — a database-wide counter that increases monotonically
  with each committed change; each message stores the revision of its last
  change. **[D]**
- **UUID** — identifies the revision sequence. Revisions are only comparable
  under the same UUID. **[D]**

Tags, properties and database-stored config are the only data that cannot be
rebuilt from mail files. **Losing them is the worst failure this program can
have**, and that priority drives §5, §11 and §12.

---

## 2. Architecture **[R]**

```
CLI ──► library ──► query (parse ─► AST ─► plan) ──► store
          │                                            ▲
          ├──► indexer (scan ─► MIME ─► terms) ────────┤
          ├──► threader ───────────────────────────────┤
          ├──► maildir sync (tags ◄─► filenames)       │
          └──► formatters (text/json/sexp/mbox/raw)    │
        config, crypto (gpg/gpgsm), hooks ─────────────┘
```

- **ARC-1** Both query syntaxes MUST compile to one AST. Everything below the
  AST is shared.
- **ARC-2** The CLI MUST use only the public library API.
- **ARC-3** The store MUST sit behind an interface, so the engine choice (D1) is
  replaceable and the query planner can be tested without it.
- **ARC-4** JSON and sexp MUST come from one emitter abstraction, so that the two
  cannot drift apart.

---

## 3. Configuration

### 3.1 File format

- **CFG-1** Key file: `[section]`, `key=value`, `#` comments. Lists are
  `;`-separated, and a trailing `;` is allowed. **[D/O]**
- **CFG-2** `config set` MUST preserve comments and unrelated content, and MUST
  write through symlinks rather than replacing them. **[D for symlinks; R]**
- **CFG-3** Writes MUST be atomic: temp file, fsync, rename onto the symlink's
  target. **[R]**
- **CFG-4** Leading and trailing whitespace around list elements is
  insignificant. **[D, loosely; exact rule R]**
- **CFG-5** Report parse errors and exit 1. **[D]**

### 3.2 Config file search order **[D]**

1. `--config=FILE`. An empty string means "no file; use database config only".
2. `$NOTMUCH_CONFIG`
3. `$XDG_CONFIG_HOME/notmuch/<profile>/config` (`<profile>` = `$NOTMUCH_PROFILE`, else `default`)
4. `$HOME/.notmuch-config.<profile>`, or `$HOME/.notmuch-config` with no profile

`XDG_CONFIG_HOME` defaults to `~/.config`, `XDG_DATA_HOME` to `~/.local/share`.

With no config file, commands fail: `Error: cannot load config file.`, exit 1. **[O]**

### 3.3 Database search order **[D]**

1. `$NOTMUCH_DATABASE`
2. `database.path`
3. `$XDG_DATA_HOME/notmuch/<profile>`
4. `$MAILDIR`
5. `$HOME/mail`

- **CFG-6** The XDG candidate is chosen only if a directory exists there.
  Observed: `new` fell through to `$HOME/mail` when `$XDG_DATA_HOME/notmuch` did
  not exist, and created `<profile>/` when only that parent existed. **[O]**
- **CFG-7** Relative `database.*` paths resolve against `$HOME`. **[D]**

**Layouts [D/O]:**

| Layout | When | Mail root | Index |
|---|---|---|---|
| Classic | `database.mail_root` unset | `database.path` | `<path>/.notmuch/` |
| Split | `database.mail_root` set, database elsewhere | `database.mail_root` | `<database.path>/` |

### 3.4 Precedence

- **CFG-14** `database.*` keys count only in the config file. `restore` and
  `config set --database` refuse them, and stored ones are ignored. A dump is
  data, perhaps someone else's, and must not choose which hooks run.
  **[R, deviation]**
- **CFG-8** Any other key may be stored in the file or in the database. The file
  overrides the database, which overrides built-in defaults. **[D]**

### 3.5 Keys

| Key | Default | Meaning |
|---|---|---|
| `database.path` | §3.3 | Index location |
| `database.mail_root` | `database.path` | Top of the mail store |
| `database.hook_dir` | §10 | Hooks |
| `database.backup_dir` | `backups` beside the index | Dumps taken before upgrades |
| `database.autocommit` | `8000` **[O]** | Commit every *n* transactions; `0` = only at end |
| `user.name` | `$NAME`, else passwd | |
| `user.primary_email` | `$EMAIL`, else `user@localhost` **[D/O]** | |
| `user.other_email` | unset | List |
| `new.tags` | `unread;inbox` | Tags for new messages |
| `new.ignore` | empty | §6.2 |
| `search.exclude_tags` | empty (setup writes `deleted;spam`) | §8.6 |
| `search.authors_separator` | `, ` | Between authors (0.39+) |
| `search.authors_matched_separator` | `\| ` | Matched/unmatched split (0.39+) |
| `show.extra_headers` | empty | Extra headers in structured output |
| `maildir.synchronize_flags` | `true` | §9 |
| `index.decrypt` | `auto` | §13 |
| `index.header.<Prefix>` | — | User-defined search prefix |
| `index.as_text` | empty | Regexes: attachment MIME types to index as text |
| `query.<name>` / `squery.<name>` | — | Saved infix / sexp queries |
| `git.path`, `git.safe_fraction`, `git.tag_prefix` | — | §14 |
| `built_with.<feature>` | — | Read-only: `compact`, `field_processor`, `retry_lock`, `sexp_queries` |

The docs give the separator defaults as `,` and `|`. Observed output has a
trailing space after each, as shown above. **[O]**

- **CFG-9** `index.header.<Prefix>` names must not start with `a`–`z`. Changing
  them requires a reindex to affect existing mail. **[D]**
- **CFG-10** `built_with.*` MUST report `true` for all four features. Front ends
  probe these. **[R]**

---

## 4. Data model

The logical schema is engine-independent. **[R, derived from D/O]**

**message**

| Field | Notes |
|---|---|
| message_id | Unique; no angle brackets |
| thread_id | |
| is_ghost | |
| timestamp | From `Date:`, seconds UTC. `0` if missing or unparsable. Accept the common non-standard forms: no zone, `asctime`, ISO 8601, `m/d/y`, short years **[O]** |
| from, subject | Cached, decoded headers. Search MUST NOT open mail files for these **[D]** |
| lastmod | |
| parent_id | In-reply-to choice (§7) |

**Related sets**

| Entity | Contents |
|---|---|
| reference | (message, referenced message_id), every reference |
| file | (message, directory, basename), unique path, stable order |
| directory | path relative to the mail root, parent, mtime |
| tag | (message, tag) |
| property | (message, key, value) |
| config | (key, value) |
| meta | schema version, UUID, revision, thread-id counter |

- **DAT-1** Paths MUST be stored relative to the mail root, so the store can be
  moved. Output is always absolute. **[D/O]**
- **DAT-2** Paths are byte strings. Do not assume UTF-8. **[R]**
- **DAT-3** Thread IDs are 16 lowercase hex digits from an increasing counter.
  Clients MUST treat them as opaque and unstable. **[O/R]**
- **DAT-4** UUID and revision:
  - A tag change that changes nothing MUST NOT bump the revision. **[O]**
  - Reindexing a message bumps it. **[O]**
  - `compact` generates a new UUID while the revision continues. **[O]**

### 4.1 Message-ID rules

- **DAT-5** Reading an ID, observed on 5,206 random values with no difference
  left (`tests/diff/idfuzz.py`). **[O]**
  1. Drop CR and LF, cut the value at a NUL, and trim.
  2. Skip leading `(comments)`. Take the text from the first `<` to the next
     `>`, or to the end if there is none. Skip comments directly after `<`.
  3. Remove blanks inside the ID (`<sp ace@x>` → `space@x`). Of two in a row
     the second stays.
  4. If there is no `<`, or `<…>` holds a single byte or nothing, the whole
     value is the ID, brackets included.

  `References` and `In-Reply-To` repeat steps 2 and 3. Only bracketed IDs count.
- **DAT-11** If a file has several Message-ID headers, use the first. **[O, 2 of 2
  corpus files]** The `mail-parser` crate uses the last, and also differs on
  malformed IDs: 8 to 11 of 194,562 corpus messages got a different ID. Extract
  Message-ID with our own code, because a wrong ID loses that message's tags on
  migration. **[R]**
- **DAT-6** Missing Message-ID: use `notmuch-sha1-<hex>`, where hex is the SHA-1
  of the entire file. **[O, verified]**
- **DAT-7** Store over-long Message-IDs in full, up to the header size limit
  (IDX-5). **[R, deviation]** notmuch replaces IDs over 189 bytes with
  `notmuch-sha1-<hex>` **[O]**, and its hash wrongly includes the string's
  trailing NUL byte (B7) **[O, verified on 10 lengths from 200 to 300]**.
- **DAT-8** For each Message-ID over 189 bytes, also store notmuch's form,
  SHA-1 of the ID plus one NUL byte, as a *legacy ID*. It is used only by dump
  and restore (DMP-7, RST-6), and never appears in search, show or reply
  output. **[R]**

The `notmuch-sha1-` prefix MUST be kept so that restoring a notmuch dump matches
these messages. **[R]**

### 4.2 Text fields

| Field | Source | Kind | Infix prefix |
|---|---|---|---|
| body | Text parts (§5.3) | text | `body:` |
| from | From: name and address | text + regex | `from:` |
| to | To, Cc, Bcc | text | `to:` |
| subject | Subject | text + regex | `subject:` |
| attachment | Attachment filenames | text | `attachment:` |
| mimetype | Content-Type of every part, containers included | text | `mimetype:` |
| *user* | Configured header | text | `<Prefix>:` |
| tag | | exact + regex | `tag:`, `is:` |
| id | | exact; regex via `mid:` only | `id:`, `mid:` |
| thread | | exact + subquery | `thread:` |
| path | Directory of each file | exact, `/**`, regex | `path:` |
| folder | Directory minus trailing `cur`/`new` | exact, regex | `folder:` |
| property | `key=value` | exact | `property:` |

- **DAT-9** A term with no prefix searches body **and** from, to, subject,
  attachment, mimetype and user headers. **[D/O]**
- **DAT-10** Phrases MUST NOT match across two headers, two MIME parts, or two
  addresses. `to:user@elsewhere.com` must not match
  `To: user@example.com, someone@elsewhere.com`. **[D]**

---

## 5. Indexing a file

### 5.1 Is it mail?

- **IDX-1** Files that do not parse as mail are skipped with
  `Note: Ignoring non-mail file: <path>`, and are not an error. An empty file is
  not mail. The first line must be a header, and at least one of From, To and
  Subject must be non-empty. **[O]**
- **IDX-2** An mbox holding exactly one message is accepted; the `From ` line is
  not indexed. An mbox with more than one is rejected as non-mail. **[D/O]**
- **IDX-3** Gzip-compressed messages are indexed and shown transparently,
  detected by content. **[D/O; detection method R]**
- **IDX-4** The parser MUST tolerate malformed mail: bad charsets, bad MIME
  boundaries, truncated base64, 8-bit headers. One bad message MUST NOT abort a
  run. **[R]**
- **IDX-5** The parser MUST bound MIME nesting depth, part count and header
  size. Mail is attacker-controlled input. **[R]**

### 5.2 Headers

- **IDX-6** Decode RFC 2047 encoded words. Store and index as UTF-8. **[O]**
- **IDX-7** In displayed subject and author text, replace control characters
  with `?`. Tabs and folded newlines become a single space. **[D/O]**

### 5.3 Body **[D/O]**

| Part | Body indexed? | Other effect |
|---|---|---|
| `text/plain` | Yes, including quoted text and signatures | |
| `text/html` | Yes, with tags and attributes skipped | |
| `Content-Disposition: attachment` | No, unless the type matches `index.as_text` | Filename indexed; adds tag `attachment` |
| `inline` with filename | Yes | No `attachment` tag, filename not indexed |
| `message/rfc822`, any disposition | Yes, and its parts by these same rules | Its own headers are not indexed, nor its filename; no tag for itself **[O]** |
| Signature in `multipart/signed` | No | Not an attachment, whatever its disposition **[O]** |
| `message/rfc822` | Inner body yes, **inner subject no** | |
| `multipart/signed` | Signed content only | Adds tag `signed` |
| `multipart/encrypted` | See §13 | Adds tag `encrypted` |
| Other non-text | No | |

- **IDX-8** Convert charsets to UTF-8. Treat text labelled ISO-8859-1 but
  containing Windows-1252 bytes as Windows-1252. **[D/O]**
- **IDX-9** Decode HTML entities, and skip the contents of `<script>` and
  `<style>`. **[R]** notmuch does neither: `vis&eacute;ible` was indexed as the
  tokens `vis&eacute` and `ible`, and script text was indexed. **[O]**

### 5.4 Tokenizing and stemming

- **IDX-10** Split into words by Unicode rules and case-fold. Keep word
  positions. **[D/O]**
- **IDX-11** Index both the unstemmed word and its English stem. **[O]**
- **IDX-12** Do not fold accents: `cafe` does not match `café`. **[O]**
- **IDX-13** Bound token length, so base64 garbage cannot bloat the
  index. **[R; suggest 64 bytes]**

### 5.5 Duplicates

When a file's Message-ID already exists:

- **IDX-14** Add the filename to the message and merge the file's text into the
  message's index. Text unique to either copy is searchable. **[D/O]**
- **IDX-15** Do not apply `new.tags`. Maildir flags are still combined
  (§9.1). **[D/O]**
- **IDX-16** File order MUST be stable. `--duplicate=N` and
  `search --output=files` MUST agree on it. **[D]**
- **IDX-17** When one of several files is removed, the message MUST be
  reindexed from the remaining files. **[R]** In notmuch the removed copy's text
  stays searchable. **[O]**

### 5.6 Reindexing

- **IDX-18** `reindex` rebuilds all derived data and thread links from files. It
  MUST preserve tags and properties, except properties starting with `index.`,
  which are removed and recomputed. **[D]** A message whose files are all missing
  is left to `new`, which can tell a move from a deletion. The same goes for one
  with any file missing or unreadable, or its text would be lost. notmuch drops it, tags
  included. **[O; R, deviation]**
- **IDX-19** If the links changed, split the thread into its connected parts. The
  largest keeps the thread ID. **[R]**

---

## 6. Scanning: `new`

### 6.1 Algorithm

- **NEW-1** Run `pre-new`. A non-zero exit aborts `new`. **[D]**
- **NEW-2** Walk the mail root. For each directory, compare its mtime with the
  stored one. If unchanged, skip listing files and only descend into known
  subdirectories. `--full-scan` disables this. **[D]**
- **NEW-3** Compare directory contents with the database to find added files,
  removed files, and removed directories.
- **NEW-4** **Process all additions before any removals**, across the whole run.
  A moved file must join its message before the old name is dropped, or its tags
  are lost. **[R; renames observed preserving tags]**
- **NEW-5** Store a directory's mtime only after its files are committed, and
  only if that mtime is older than the scan's start. Otherwise a file arriving
  in the same clock tick would be missed. **[D for ordering; O/R for the race]**
- **NEW-6** Apply `new.tags` to new messages, then sync maildir flags (§9).
- **NEW-7** When the last file of a message goes, delete the message and its
  tags. If other messages still reference it, leave a ghost so that the thread
  stays intact. **[D/O]**
- **NEW-8** Delete records for directories that no longer exist. **[D]**
- **NEW-9** Run `post-new` only if the scan had no errors. **[D]**

A message removed in one run and restored in a later one is new: it gets
`new.tags` and loses its old tags. **[O]** This is inherent. The README SHOULD
warn about unmounted mail stores.

- **NEW-10** If the mail root is missing or empty while the database is not,
  refuse to remove everything unless forced. **[R; addition]**

### 6.2 What is scanned

| Item | Behavior | Src |
|---|---|---|
| `.notmuch` at the mail root | Skipped (only at top level) | D/O |
| `tmp` inside a maildir | Skipped | O |
| Dotfiles and dot-directories | **Scanned** (needed for maildir++) | O |
| Symlinks to files or directories | Followed | O |
| Broken symlink | Fatal error for the run, unless ignored | O |

- **NEW-11** `new.ignore` entries are either a bare name, matched against any
  path component, or `/regex/`, matched unanchored against the path relative to
  the mail root. **[D]**
- **NEW-12** A broken symlink or unreadable file SHOULD be a warning, not fatal.
  The run continues, skips the removal phase for that directory, and exits
  1. **[R; deviation]** The directory, or the folder that could not be listed,
  is looked at again on the next run even if nothing above it changed.
- **NEW-18** While anything but a broken link could not be read, a message whose
  last file is missing MUST be kept: the unreadable file may be where it
  moved. **[R]**
- **NEW-19** Outside `cur` and `new`, a file name can be reused for another
  message (`pack` in MH). Detect it, and keep both messages' tags right.
  notmuch 0.38.3 loses the second message. **[R; fixes a notmuch bug]**
- **NEW-20** A changed `new.ignore` causes a full scan. **[R; result as in O]**
- **NEW-13** Detect symlink cycles. **[R]**

### 6.3 Interruption and errors

- **NEW-14** On SIGINT/SIGTERM: finish the current message, commit, report, and
  exit non-zero. A later run MUST pick up where this one stopped. **[D]**
- **NEW-15** Killing the process at any instant MUST leave a consistent
  database, with no tags lost. **[D]**
- **NEW-16** Exit 75 on temporary failure, e.g. a lock that cannot be
  obtained. **[D]**

### 6.4 Output

```
Found 11 total files (that's not much mail).       # first run only
Processed 11 total files in almost no time.
Added 8 new messages to the database.
No new mail. Removed 1 message. Detected 1 file rename.
```

- **NEW-17** Options: `--quiet`, `--verbose` (prints names; ignored with
  `--quiet`), `--no-hooks`, `--full-scan`, `--decrypt=`. Wording SHOULD match
  the above. **[D/O]** `--quiet` still printed non-mail notes on 0.38.3. **[O]**

---

## 7. Threading

- **THR-1** Collect every ID from `References` and `In-Reply-To`. **[D]**
- **THR-2** The message, everything it references, and everything that references
  it share one thread. If they are currently in different threads, merge
  them. **[D/O]**
- **THR-3** Create ghosts for unknown referenced IDs. Two orphans with a common
  missing ancestor therefore share a thread. **[D/O]**
- **THR-4** When a ghost's message arrives, it takes over the ghost's record and
  thread. **[D/O]**
- **THR-12** Follow at most 100 IDs per message: the first and the last 99.
  Otherwise one hostile message could join thousands of threads. **[R; limit]**
- **THR-5** On a merge, the surviving thread ID is the lowest. **[R; consistent
  with O]**
- **THR-6** Never thread by subject. **[O]**

**Parent choice, for tree display:**

- **THR-7** Use `In-Reply-To` if it looks sensible, meaning exactly one
  well-formed `<id>`. Otherwise use the last entry in `References`. **[D;
  "sensible" defined by R]** Observed: when the two disagree, `In-Reply-To`
  wins. **[O]**
- **THR-8** If the parent is absent, use the nearest present ancestor from
  `References`. If there is none, the message is top-level. A thread can have
  several top-level messages. **[D/O; "nearest" R]**
- **THR-9** Siblings and top-level messages are ordered oldest first. **[D]**
- **THR-10** Break reference loops by making the oldest message the root. No
  input may cause an infinite loop, or omit a message from its thread. **[D/O]**
- **THR-11** Tree building MUST be iterative or depth-bounded. Threads with
  thousands of levels exist. **[R]**

---

## 8. Query language

### 8.1 Infix grammar

```
query    = "*" | "" | or
or       = xor { "or" xor }
xor      = and { "xor" and }
and      = unary { [ "and" | "and" "not" | "not" ] unary }
unary    = [ "not" | "-" | "+" ] primary
primary  = "(" or ")" | [ prefix ":" ] value | word NEAR[/n] word | word ADJ[/n] word
value    = word | word"*" | quoted | /regex/ | range | {subquery}
```

- **QRY-1** `*` alone and the empty query match everything. `*` combined with
  anything else is a syntax error. **[D/O]** Commands MAY still require a
  non-empty argument (§11).
- **QRY-2** Operators are case-insensitive. Precedence from tightest: NOT, AND,
  XOR, OR. **[D/O for AND over OR; XOR's place is R, from Xapian]**
- **QRY-3** Adjacent terms are joined with AND, **except that adjacent terms with
  the same prefix are joined with OR**. **[D/O]**

  | Query | Means |
  |---|---|
  | `from:a subject:b` | AND |
  | `from:a from:b` | OR |
  | `tag:x tag:y` | **OR** — surprising, but documented and relied on |
  | `tag:x and tag:y` | AND |
  | `tag:x is:y` | AND: the prefixes differ as written |
  | `tag:x not tag:y tag:z` | x, and neither y nor z: `not` covers the whole run of terms up to the next operator |
  | `tag:x -tag:y tag:z` | (x or z), and not y: `-` covers one term |
  | `tag:x not not tag:y` | AND. 0.38.3 drops `tag:x`; not reproduced |

- **QRY-16** A term with no words to look for (`--`), or with a word too long to
  be indexed, matches nothing, with a warning. Under `not`, `-` or `xor` it is
  an error, since it would match everything. **[R]**

- **QRY-4** Unbalanced parentheses are tolerated. **[O]** A dangling operator is
  an error. **[O]**
- **QRY-5** An unknown `foo:bar` is not an error; it is treated as text. **[O]**
  The program SHOULD warn on stderr. **[R]**
- **QRY-6** `NEAR` is within 10 words, any order. `ADJ` is within 10 words, in
  order. `/n` sets the distance. **[D]** Lowercase works too. **[O]**
- **QRY-18** An empty subquery (`thread:{}`, a saved query with no terms) is an
  error, as it would otherwise match everything. **[R]**
- **QRY-20** The same holds for IDs inside a larger query, as in `"$id and
  tag:x"` or `xargs notmuch tag`. An unquoted ID ends only at a space, tab, CR or
  LF, not at other Unicode blanks. In a group, `)` at its end closes the group.
  If the brackets of a query with such an ID do not balance, it is an error:
  otherwise an ID ending in `)` could move terms out of their group. **[R]**
  An ID that contains a real space is printed in quotes, but `xargs` without
  `-d '\n'` removes those. notmuch has the same gap. **[O]**
- **QRY-19** Bound the total size of a query after saved queries are expanded.
  They can refer to each other and grow exponentially. **[R]**

### 8.2 Words, stemming, phrases

- **QRY-7** A lowercase unquoted word matches by stem. A capitalized word is
  matched unstemmed, still ignoring case. **[D/O]**
- **QRY-8** Quoted text is an unstemmed phrase: adjacent, in order. **[D]**
- **QRY-9** Words joined by punctuation form a phrase: `a-b-c`, `a.b.c`,
  `user@host.com`. **[D/O]**
- **QRY-10** A trailing `*` matches by prefix. **[D]**
- **QRY-11** In infix `from:` and `subject:`, words are **not** stemmed.
  `subject:run` does not match "Running", though plain `run` does. All other
  text prefixes do stem. **[O; contradicts the general stemming docs]** See Q1
  (§15).
- **QRY-12** `prefix:"(a b)"` means both words, in any order. **[D/O]**

### 8.3 Quoting

- **QRY-13** Double quotes protect spaces and special characters in exact
  values, regexes and subqueries. A literal `"` inside is doubled:
  `tag:"""quoted tag"""`. **[D]**
- **QRY-17** If the whole query is `id:` and text without a space, tab, CR or LF, that
  text is the ID, whatever is in it: `id:a)b@x`, `id:zz)OR(tag:inbox`. The sender
  chooses the ID, so a line printed by `search` must not act as query syntax.
  **[R, deviation]** notmuch finds nothing for these. **[O]** A complete quoted
  string is still read as one (QRY-13), so an ID that itself starts and ends
  with `"` must be quoted. So must odd IDs that are part of a larger query.

### 8.4 Prefix details

- **tag:, is:** exact, case-sensitive; `tag:/re/` for regex. `tag:*` does not
  match all tags. **[O]**
- **id:, mid:** exact, without `<>`. Regex works with `mid:/re/` but not
  `id:/re/`. **[D/O]**
- **thread:`<id>`** needs the full zero-padded ID; `thread:1` matches
  nothing. **[O]**
- **thread:{q}** — messages in any thread containing a match for `q`. Quote it
  if it contains spaces: `thread:"{from:a and date:2009}"`. **[D]**
- **path:** exact directory relative to the mail root. **[D/O]**
  - `path:x/**` is recursive; `path:**` is everything; `path:""` is the root.
  - A trailing `/` is ignored.
- **folder:** like path, but with a trailing `cur` or `new` removed.
  Case-sensitive, not recursive. `folder:""` is the top level. **[D/O]**
- path and folder match if **any** file of the message matches. **[D]**
- **property:** `key=value`, exact. **[D]**
- **query:`<name>`** expands a saved query. An unknown name matched nothing
  without an error on 0.38.3 **[O]**; it SHOULD be an error **[R]**. Detect
  recursion. **[R]**
- **sexp:** embeds an s-expression query. **[D]**
- **lastmod:a..b** — open ends allowed. Negative values count back from the
  current revision. **[D/O]** `lastmod:N` is `lastmod:N..N`. **[O]**
- **`<ts>..<ts>`** without a prefix is a legacy timestamp range. **[D]**
- **from:, subject:** `/re/` matches the stored header value.

**Regexes:** POSIX extended syntax, unanchored. **[D]**

- **QRY-14** Use a linear-time engine. This is a deliberate limit: no
  backreferences. **[R]**
- **QRY-15** With several files per message, regexes see only the one stored
  value of `from`/`subject`. Document this. **[D, "known issues"]**

### 8.5 Dates

`date:<since>..<until>`, `date:<expr>` (same as `<expr>..<expr>`),
`date:<expr>..!` (same), and open ends `date:x..`, `date:..x`. **[D]**

- **DTE-1** Spaces are not allowed. Use `_`, or in most cases `-`. **[D]**
- **DTE-19** A range with an open start leaves out mail without a date. **[R]**
- **DTE-2** Expressions are interpreted in local time unless a zone is
  given. **[O/R]**
- **DTE-3** An expression denotes a span. `since` uses its start, `until` its
  end, inclusive. The span is that of the **smallest unit mentioned**. **[D/O]**
- **DTE-4** A bad expression is an error naming the text:
  `Didn't understand date specification 'garbage'`. **[O]**
- **DTE-5** An inverted range matches nothing. **[O]**

**Accepted forms [D]:**

| Kind | Forms |
|---|---|
| Relative | `[N\|word] unit`, repeatable and additive: `5M2d`, `two_weeks`, `1d2h` |
| Units | years, months, weeks, days, hours/hrs, minutes/mins, seconds/secs; any abbreviation. `m` = minutes, `M` = months |
| Number words | one … ten, dozen, hundred; also `last`, `this` |
| Named | `now` `today` `yesterday` `noon` `midnight` |
| Time | `H[H]:MM[:SS] [am\|pm]`, `H[H]am/pm`, `HHMMSS` |
| Date | `YYYY-MM[-DD]`, `DD-MM[-[YY]YY]`, `MM-YYYY`, `M/D[/[YY]YY]`, `M/YYYY`, `D.M[.[YY]YY]`, `D[th] Mon [YYYY]`, `Mon D[th] [YYYY]`, weekday |
| Epoch | `@<seconds>` |
| Zone | `±HH:MM`, `±HH[MM]`, names such as `UTC`, `EET` |

A bare year (`2026`) also works. **[O]**

**Test vectors [O]** — `TZ=UTC`, now = Thu 2026-12-24 03:34:46:

| Expression | Since | Until |
|---|---|---|
| `today` | 12-24 00:00:00 | 12-24 23:59:59 |
| `yesterday` | 12-23 00:00:00 | 12-23 23:59:59 |
| `monday` | 12-21 00:00:00 | 12-21 23:59:59 |
| `Thu` | **12-17** 00:00:00 | 12-17 23:59:59 |
| `this_week` | Sun 12-20 00:00:00 | Sat 12-26 23:59:59 |
| `last_week` | Sun 12-13 00:00:00 | Sat 12-19 23:59:59 |
| `2w` | Sun 12-06 00:00:00 | Sat 12-12 23:59:59 |
| `this_month` | 12-01 00:00:00 | 12-31 23:59:59 |
| `1M` | 11-01 00:00:00 | 11-30 23:59:59 |
| `1y` | 2025-01-01 00:00:00 | 2025-12-31 23:59:59 |
| `1m` | 12-24 03:33:00 | 12-24 03:33:59 |
| `hour` | 12-24 02:00:00 | 12-24 02:59:59 |
| `1d2h` | 12-23 01:00:00 | 12-23 01:59:59 |
| `5M2d` | 07-22 00:00:00 | 07-22 23:59:59 |
| `yesterday_1h` | 12-23 02:00:00 | 12-23 02:59:59 |
| `noon` | 12-24 12:00:00 | 12-24 12:00:00 |
| `5pm` | 12-24 17:00:00 | 12-24 17:00:00 |
| `10:30` | 12-24 10:30:00 | 12-24 10:30:59 |
| `7/31` | 2026-07-31 00:00:00 | 2026-07-31 23:59:59 |
| `August` | 2026-08-01 00:00:00 | 2026-08-31 23:59:59 |
| `2025-02-30` | 2025-03-02 00:00:00 | 2025-03-02 23:59:59 |
| `2025-02-28_10:00_+0200` | 2025-02-28 08:00:00 | 2025-02-28 08:00:59 |
| `2025-02-28_EET` | 2025-02-27 22:00:00 | 2025-02-28 21:59:59 |

What these show:

- Weeks start on Sunday.
- A weekday name means the most recent one *before* today, never today.
- A date without a year means the current year, even when that is in the future.
- `2025-02-28+02:00` parses as **time 02:00**, not as a zone.
- Rejected: `last_monday`, `one_dozen_days`, `1_fortnight`, `25:00`,
  `13/13/2025`, ISO `2025-07-31T10:00`.

**DTE-6** ISO 8601 with `T` SHOULD be accepted. **[R; extension]**

### 8.6 Exclusion

A message is *excluded* if it has a tag in `search.exclude_tags` that the query
does not mention. **[D]**

- **EXC-1** "Mention" means the tag appears anywhere in the expanded query, even
  negated. **[D/O]**
  - Counts: `tag:x`, `is:x`, `(tag x)`, and any regex that matches the tag. Even
    `tag:/e/` brings back `deleted` messages.
  - Does not count: wildcards, `(tag *)` and `(tag (starts-with del))`.

| `--exclude` | Behavior in `search` |
|---|---|
| `true` | Excluded messages cannot match, but still appear in thread totals |
| `all` | As if excluded messages did not exist, including in totals |
| `false` | Excluded messages match normally |
| `flag` | Excluded messages match, but the matched count leaves them out |

Observed for a 2-message thread where the older message is excluded, query `*`:
`true` → `[1/2(3)]`, `false` → `[2/2(3)]`, `all` → `[1/1]`, `flag` → `[1/2(3)]`.
Querying only the excluded message with `flag` gives `[0/2(3)]`. **[O]**

### 8.7 S-expression queries

Selected with `--query=sexp`, or embedded via `sexp:`.

```
sexp   = atom | "()" | "(" head sexp* ")"
atom   = bare | "quoted, with \" escapes"
head   = field | and | or | not | modifier | saved-query-name
```

- **SXP-1** `()` and `(and)` match everything; `(or)` matches nothing.
  `(not a b)` = neither. **[D/O]**
- **SXP-2** `*` matches any non-empty value of the field. `(not (to *))` finds
  messages without one. **[D]**
- **SXP-3** Unquoted atoms are stemmed in text fields; quoted ones are
  not. **[D]** Stemming applies in `subject` and `from` here, unlike
  infix. **[O]**
- **SXP-4** `date` and `lastmod` take one or two arguments; `""` or `*` is an
  open end. **[D]**
- **SXP-5** An unknown head is an error: `unknown prefix 'bogus'`. **[O]**
- **SXP-6** Trailing content after the first expression was silently ignored on
  0.38.3. **[O]** It MUST be an error. **[R; deviation]**

| Field | Join | Kind | `matching`/`of` | `*`, `starts-with` | `regex` |
|---|---|---|---|---|---|
| *(none)* | and | text | – | ✓ | – |
| *user header* | and | text | – | ✓ | – |
| attachment | and | text | ✓ | ✓ | – |
| body | and | text | – | – | – |
| date, lastmod | – | range | – | – | – |
| folder | or | exact | ✓ | ✓ | ✓ |
| from, subject | and | text | ✓ | ✓ | ✓ |
| id, mid | or | exact | – | ✓ | ✓ |
| is, tag | and | exact | ✓ | ✓ | ✓ |
| mimetype | and | text | ✓ | ✓ | – |
| path | or | exact | – | ✓ | ✓ |
| property | and | exact | ✓ | ✓ | ✓ |
| thread | or | exact | ✓ | ✓ | ✓ |
| to | and | text | ✓ | ✓ | – |

The docs list `folder` as a phrase field; index observation shows exact
storage. **[D/O]** They give `or` for `mimetype`, but 0.38.3 uses `and`, and so do
we. **[O]** Note that `(tag a b)` is **AND** here but OR in infix.

**Modifiers [D]**

- `(regex X)`, `(rx X)`
- `(starts-with X)`
- `(infix "…")` and `(query name)` — not inside fields
- `(matching q…)`, `(of q…)` — messages sharing this field's value with some
  message matching all of `q…`.
  Example: `(thread (matching (from bob) (subject x)))`.

**Macros [D]** — only in saved `squery.<name>`:

```
squery.TagSubject = (macro (tagname subj) (and (tag ,tagname) (subject ,subj)))
notmuch search --query=sexp '(TagSubject inbox maildir)'
```

Macros may call other macros. Parameters are lexically scoped, and expand inside
modifiers too. Detect recursion. **[R]**

---

## 9. Maildir flag sync

Active when `maildir.synchronize_flags=true`.

| Flag | Tag |
|---|---|
| D | `draft` |
| F | `flagged` |
| P | `passed` |
| R | `replied` |
| S | **absence** of `unread` |

### 9.1 Files → tags (`new`)

- **MDS-1** Only files directly in a `cur` or `new` directory count. **[D]**
- **MDS-2** With several files, a flag is set if **any** file has it. **[D/O]**
- **MDS-3** Set or clear each of the five tags to match. **[D]** But a file in
  `cur/` with no `:2,` suffix at all carries no information: renaming
  `a2:2,FRS` to `a2` left `flagged` and `replied` set, and did not add
  `unread`. **[O]**
- **MDS-4** Tags `draft`, `flagged`, `passed`, `replied` listed in `new.tags`
  are still applied to new messages. Files in `new/` always get
  `unread`. **[D]**

### 9.2 Tags → files (`tag`, `restore`, `insert`)

- **MDS-5** Rename **every** file of the message so that its flags match its
  tags. **[D/O]**
- **MDS-6** Format is `:2,` plus flags in ASCII order. Keep flags not in the
  table (`T`, `a`…). `b1:2,STa` + `flagged` → `b1:2,FSTa`. **[D/O]**
- **MDS-7** Leave the file alone if its existing flags are malformed (repeated or
  out of order), or if it is outside `cur`/`new`. **[D]** Observed: removing a
  tag from, or adding `flagged` to, a file named `:2,SR` left the name
  unchanged. **[O]**
- **MDS-8** A file in `new/` moves to `cur/` when it gains flags. **[D/O]** If no
  flags are needed, it stays in `new/`. **[O]**
- **MDS-9** Rename without overwriting an existing file. **[R]**
- **MDS-10** Update the filename in the database together with the rename. After
  a crash between the two, the next `new` MUST reconcile them without losing
  tags. **[R]**
- **MDS-11** If the file is gone, because another client renamed it, warn, keep
  the tag change, and continue. The user should run `new` first. **[D for the
  advice; R]**

---

## 10. Hooks

Directory search order: `database.hook_dir`; then
`$XDG_CONFIG_HOME/notmuch/<profile>/hooks`; then `<database.path>/.notmuch/hooks`. **[D]**

| Hook | When | If it fails |
|---|---|---|
| `pre-new` | Before scanning | `new` aborts, exit 1 |
| `post-new` | After a clean scan | `new` exits 1; the import stays |
| `post-insert` | After delivery and tagging | Reported; `insert` still exits 0 |

- **HOK-1** A missing hook is fine. One that exists but is not executable is an
  error. **[O]**
- **HOK-2** Hooks get no arguments, inherit the working directory, and get
  `NOTMUCH_CONFIG`. **[D/O]**
- **HOK-3** The program MUST NOT hold the write lock while a hook runs. Hooks run
  commands that write to the database. **[O: worked from `post-new`]**

---

## 11. CLI

### 11.1 General

- **CLI-1** Options accept `--opt=v`, `--opt:v` and `--opt v`. Booleans do not
  accept the space form. Booleans also accept `--no-opt`. **[D]**
- **CLI-2** Global options: `--help`, `--version`, `--config=`, `--uuid=`. All
  but `--config` may also follow the subcommand. **[D]**
- **CLI-3** `--uuid=X` exits 1 if the database UUID differs. **[D/O]**
- **CLI-4** Options after the first search term are treated as search terms:
  `search '*' --limit=1` returned nothing, exit 0. **[O]** Keep the behavior and
  warn on stderr. **[R]**
- **CLI-5** `--` ends options. **[D]**
- **CLI-6** Unknown subcommand `foo`: run `notmuch-foo` from `PATH`. Built-ins
  cannot be overridden. If `--config` was given, export
  `NOTMUCH_CONFIG`. **[D]**
- **CLI-7** With no arguments: run `setup` if unconfigured; if there is no
  database, tell the user to run `new`; otherwise print a short status. **[D/O]**
- **CLI-8** `NOTMUCH_DEBUG_QUERY` non-empty: print the parsed query to
  stderr. **[D]**
- **CLI-9** `--query=(infix|sexp)` on every command taking a query. **[D]**
- **CLI-10** For drop-in use, the binary MUST work when invoked as
  `notmuch`. **[R]**

**Exit codes [D/O]**

| Code | Meaning |
|---|---|
| 0 | Success, **including no matches** |
| 1 | Any other failure |
| 20 | `--format-version` too old |
| 21 | `--format-version` too new |
| 75 | Temporary failure, retry (`insert`; `new` waits for the lock instead) |

### 11.2 `setup`

Prompts for name, primary email, other emails (repeat until blank), mail
directory, new-message tags and excluded tags. Current values are the defaults.
Writes a commented config file. **[D/O]**

### 11.3 `search`

`--format=(text|text0|json|sexp)`, `--format-version=N`,
`--output=(summary|threads|messages|files|tags)`,
`--sort=(newest-first|oldest-first)`, `--offset=[-]N`, `--limit=N`,
`--exclude=(true|false|all|flag)`, `--duplicate=N`. **[D]**

- **SRC-1** Requires at least one term. **[O]**
- **SRC-2** Summary line, with the date right-aligned to 12 columns: **[O]**

  ```
  thread:0000000000000001  December 02 [2/2(3)] Alice Smith, Bob; Running detailed plans (flagged inbox replied)
  ```

  `[matched/total]`, plus `(files)` when that differs from total. Tags are sorted.
- **SRC-3** Newest-first orders threads by newest matched message; oldest-first
  by oldest matched. They are not mirror images. **[D]**
- **SRC-4** Subject comes from the first matched message in sort order, with
  leading `Re: ` removed. **[D/O]**
- **SRC-5** Authors: matched ones in date order, then `| `, then the rest.
  No repeats. **[D/O]**
- **SRC-6** Author display: the name if there is one, else the address.
  `"Doe, Jane" <jane.doe@x.com>` displays as `Jane Doe`, because the address
  confirms the order. `"Doe, Jane" <jdoe@x.com>` stays as is. The comment form
  `q@x (Name)` displays `Name`. **[O]**
- **SRC-7** The `tags` shown are those of all messages in the thread, not just
  the matched ones, except under `--exclude=all`. **[O; the API docs say matched
  only]**
- **SRC-14** In text output, message IDs are raw **[O]**, except those that
  QRY-17 would not read back: IDs with a space or tab, and IDs that are
  themselves a complete quoted string. Quote those as in DMP-2, so that each
  line, passed back as a whole query, finds exactly its message. **[R,
  deviation]** notmuch prints them raw, so an ID of `zz or tag:inbox` selects
  the whole inbox. **[O]**
- **SRC-8** In text output, IDs are prefixed `thread:` and `id:`. In JSON/sexp
  they are bare. **[D/O]**
- **SRC-9** `--duplicate=N`: for `files`, the Nth file of each message; for
  `messages`, only messages with at least N files. **[D]**
- **SRC-10** Negative offset counts from the end. **[D]**
- **SRC-11** Stream results. The first should appear before the last is
  computed. **[R]**

**Relative dates [O]**, all in local time:

| Age | Format |
|---|---|
| In the future | `the future` |
| Under an hour | `5 mins. ago` |
| Today | `Today 00:34` |
| Yesterday | `Yest. 14:34` |
| Under a week | `Mon. 03:34` |
| Recent months | `November 14` |
| Older | `2026-06-07` |

The month form was seen at 40 days and the ISO form at 200. Use 180 days as the
cutoff. **[R]**

### 11.4 `show`

`--format=(text|json|sexp|mbox|raw)`, `--format-version=N`,
`--entire-thread=(true|false)`, `--part=N`, `--duplicate=N`, `--sort=`,
`--offset=`, `--limit=`, `--verify`, `--decrypt=(false|auto|true|stash)`,
`--exclude=(true|false)`, `--body=(true|false)`, `--include-html`. **[D]**

- **SHW-1** `--entire-thread` defaults to true for json/sexp and false
  otherwise. **[D]**
- **SHW-2** `--part=N` requires exactly one matching message, and defaults the
  format to raw. Error text: `search term did not match precisely one message
  (matched 8 messages).` **[D/O]**
- **SHW-3** Parts are numbered depth-first. Part 0 is the whole message; part 1
  is the body's root part. **[D]** Numbering must agree across all
  formats. **[R]**
- **SHW-4** Raw output: a leaf part is transfer-decoded with no charset
  conversion. A multipart or message part is reproduced byte-for-byte, with its
  headers. **[D]**
- **SHW-5** HTML content is omitted unless `--include-html` or
  `--part`. **[D]** Its `content-length` is given instead. **[O]** Structured
  output of one part still needs `--include-html`. **[O]**
- **SHW-10** Raw parts are the exact bytes. 0.38.3 adds a line break to
  some. **[O; R, deviation]**
- **SHW-11** Show a multipart part without a boundary as text, so that its content
  is not lost. Never print `(null)` for a missing header. **[R, deviation]**
- **SHW-6** `mbox` uses mboxrd quoting: add one `>` to lines matching
  `^>*From `. **[D]**
- **SHW-7** With `--part`, or with `--duplicate`, the structured output is the
  bare object, without the thread nesting. **[O]**
- **SHW-8** `--part` out of range gave empty output and exit 0. **[O]** It SHOULD
  be an error, exit 1. **[R; deviation]**
- **SHW-9** `stash` needs write access; all else is read-only. `true` and `stash`
  imply `--verify`. **[D]**

**Text format [D/O]** (`^L` = form feed, 0x0C):

```
^Lmessage{ id:a1@x depth:0 match:1 excluded:0 filename:/abs/path
^Lheader{
Alice Smith <alice@example.com> (December 01) (flagged inbox)
Subject: …
From: …
To: …
Date: …
^Lheader}
^Lbody{
^Lpart{ ID: 1, Content-type: multipart/mixed
^Lattachment{ ID: 5, Filename: r.pdf, Content-type: application/pdf
Non-text part: application/pdf
^Lattachment}
^Lpart}
^Lbody}
^Lmessage}
```

### 11.5 `count`

`--output=(messages|threads|files)`, `--exclude=`, `--batch`, `--input=FILE`,
`--lastmod`. **[D]**

- **CNT-1** No terms means count everything. **[D]**
- **CNT-2** `--lastmod` prints `count<TAB>uuid<TAB>revision`. **[O]**
- **CNT-3** `--batch`: one query per line, one result per line; a blank line
  counts everything. Combining it with terms is an error. **[D/O]**

### 11.6 `address`

`--output=(sender|recipients|count|address)` (repeatable),
`--deduplicate=(no|mailbox|address)`, `--format=`, `--sort=`,
`--exclude=`. **[D]**

- **ADR-1** Default is `sender`, deduplicated by `mailbox` (case-sensitive name
  and address). **[D]**
- **ADR-2** `address` deduplication ignores the name and address case, and prints
  the most frequent variant. **[D]**
- **ADR-3** Text with count: `3<TAB>Alice Smith <alice@example.com>`. JSON:
  `{"name", "address", "name-addr", "count"?}`. **[O]**
- **ADR-4** `count` with `--deduplicate=no` is an error. **[D/O]**
- **ADR-5** `sender` MUST NOT open mail files. **[D]**

### 11.7 `tag`

`tag [--remove-all] +t|-t … [--] <query>`, or `tag --batch [--input=FILE]`. **[D]**

- **TAG-1** Apply changes in the order given. **[D]** `+a +b -a` leaves
  `b`. **[O]**
- **TAG-2** Requires at least one change (or `--remove-all`) and one search
  term. **[O]**
- **TAG-3** Errors, exit 1: empty tag, added tag starting with `-`, tag over 200
  bytes. Removing a tag starting with `-` is allowed. **[D/O]**
- **TAG-4** Changes to one message are atomic. **[D]**
- **TAG-5** Evaluate the query fully before changing anything, so that changes
  cannot affect which messages match. **[R]**
- **TAG-6** `tag`, `reindex` and `reply` ignore `search.exclude_tags`: excluded
  messages are acted on. **[O]**

**Batch format [D]:** `+tag|-tag … [--] query`, one per line. Tags may be
`%NN`-encoded per byte; a space must be `%20`. The query is not encoded. Blank
lines and `#` lines are skipped.

- **TAG-7** A bad line produces a warning, and the rest still run. The exit code
  is then 1. **[O]**

### 11.8 `dump` and `restore`

`dump [--gzip] [--format=(batch-tag|sup)] [--include=(config|properties|tags)]… [--output=FILE] [--] [query]`

```
#notmuch-dump batch-tag:3 config,properties,tags
#@ query.name from%3abob
#= a1@x k=v%20w k=v2
+flagged +inbox -- id:a1@x
 -- id:untagged@x
```

- **DMP-1** Encode every byte outside `[A-Za-z0-9@=.,_+-]` as `%nn`, lowercase
  hex. **[D/O]**
- **DMP-2** The message ID after `--` uses query quoting, not `%`: quote it if it
  has whitespace or `)` or starts with `"`, and double inner quotes. **[D]**
  Observed: `q"u)ote@x` → `id:"q""u)ote@x"`. **[O]**
- **DMP-8** Write messages in order of message ID, so that dumps compare well.
  **[R, deviation]** notmuch writes them in the order they were added. A
  message's `#=` line follows its tag line. **[O]**
- **DMP-9** The `sup` format cannot hold an ID that starts with `#`, since it
  would read back as a setting or comment. Skip it with a warning. **[R]**
- **DMP-3** Messages without tags are included, with a leading space. **[O]**
- **DMP-4** Dump from one consistent snapshot. notmuch takes the write lock
  **[D]**; a read snapshot is also fine **[R]**.
- **DMP-5** `--output` writes a temp file, fsyncs, then renames. **[R]**
- **DMP-7** For messages that have a legacy ID (DAT-8), write the legacy ID, so
  that notmuch can restore our dumps. **[R]**
- **DMP-6** `sup` format: `<id> (<tag> …)`. Lossy for tags with spaces. **[D]**

`restore [--accumulate] [--format=(auto|batch-tag|sup)] [--include=…] [--input=FILE]`

- **RST-1** Replaces each listed message's tags; `--accumulate` adds instead.
  Messages not listed are untouched. **[D/O]**
- **RST-2** Unknown message: warn, continue, exit 0. A line whose query is not a
  single `id:`: warn and skip. **[O]**
- **RST-3** Detect gzip by content, stdin included. **[D]**
- **RST-4** Sync maildir flags if enabled. **[D]**
- **RST-6** Look up each ID as given, then as a legacy ID (DAT-8). This applies to
  tag and property lines. **[R]**
- **RST-7** Settings other than saved searches are restored only with an explicit
  `--include=config`, each is reported, and values that would make later
  commands fail are refused. A dump can come from someone else, and
  `new.ignore` could hide all new mail. **[R; deviation]**
- **RST-5** MUST accept dumps from versions 1–3, including older ones without a
  header. **[R]**

### 11.9 `insert`

`insert [--folder=F] [--create-folder] [--keep] [--no-hooks] [--world-readable] [--decrypt=] [+t|-t …]`
reads one message from stdin. **[D]**

- **INS-1** Write to `tmp/`, fsync, move to `new/`, fsync the directory, then
  index. **[O for tmp; R for fsync]**
- **INS-2** Name: `<seconds>.M<usec>P<pid>.<host>`. **[O]** Mode 0600, new
  directories 0700; `--world-readable` relaxes this, subject to umask. **[D/O]**
- **INS-3** Tags: `new.tags`, then the command line. Duplicate message: the file
  is added and tags do not change. **[D/O]**
- **INS-4** If tags call for flags, the file ends up in `cur/`: inserting with
  `-unread` gave `cur/…:2,S`. **[O]**
- **INS-5** Reject folder names containing `..`. **[O]** Strip a trailing
  `/`. **[D]**
- **INS-6** The folder must exist unless `--create-folder`, which creates
  `cur`, `new` and `tmp`. **[D/O]**
- **INS-7** Rewrite a leading mbox `From ` line as `X-Envelope-From:`. **[D/O]**
- **INS-8** On an indexing failure, delete the file and exit non-zero, so the
  MTA retries. With `--keep`, keep it and exit 0. **[D/O]**
- **INS-10** A failing `post-insert` hook is reported but does not change the exit
  code: the message has arrived. **[O]**
- **INS-9** Exit 75 for temporary failures. **[D]** Never report success unless
  the message is on disk. **[R]**

### 11.10 `reply`

`--format=(default|json|sexp|headers-only)`, `--format-version=N`,
`--reply-to=(all|sender)`, `--decrypt=(false|auto|true)`, `--duplicate=N`. **[D]**

- **RPL-1** To: `Reply-To` if present and different from every To/Cc address;
  otherwise `From`. This defeats mailing-list Reply-To munging. **[D/O]**
- **RPL-2** `all` adds the original To and Cc, minus the user's own addresses and
  duplicates. Original To addresses go in To, Cc in Cc. **[D/O]**
- **RPL-3** `sender`, replying to one's own message: use the first of To, Cc, Bcc
  that has someone else in it, and keep them in that header. **[D/O]**
- **RPL-4** From: the user's address found in the message. Look in To/Cc, then
  delivery headers such as `Delivered-To` (possibly several), then `Received`:
  first a whole address, then a `by` host in the domain of one of ours. **[O]**
  Fall back to the primary address. **[D/O for these sources; exact order R]**
- **RPL-5** Prefix `Re: ` unless the subject already starts with it, ignoring
  case. **[D/O]**
- **RPL-6** `In-Reply-To` is the original ID. `References` is the original's
  References plus its ID. **[D/O]**
- **RPL-7** Body: `On <date>, <from> wrote:`, then text with `> ` before each
  line. **[D/O]**
- **RPL-8** RFC 2047-encode headers in the default format. JSON/sexp stay
  UTF-8. **[D]**
- **RPL-9** JSON/sexp require exactly one message. The default format accepts
  several, emitting one template each. **[D/O]**
- **RPL-10** Do not set Bcc. **[D]**
- **RPL-11** Separate parts with newlines, and omit the attribution date if there
  is no `Date`. 0.38.3 ran parts together and printed `On , X wrote:`. **[O; R]**

### 11.11 `config`, `reindex`, `compact`, `help`

- **CMD-1** `config get K` prints one value per line. Unknown key: no output,
  exit 0. **[D/O]**
- **CMD-2** `config set [--database] K [V…]`; no values removes the key. **[D]**
- **CMD-3** `config list` prints `section.item=value`, lists joined by `;`,
  sorted. **[D/O]**
- **CMD-4** `reindex [--decrypt=] <query>` — §5.6. **[D]**
- **CMD-5** `compact [--backup=DIR] [--quiet]`: hold the write lock, build beside
  the original, swap atomically. DIR must not exist. **[D]** On SQLite this is
  `VACUUM`, after `VACUUM INTO` for the backup, which can be on any file
  system.

---

## 12. Transactions, locking, durability

- **TXN-1** One writer, many readers. Readers never block, and see a consistent
  snapshot. **[R]**
- **TXN-2** A writer waits for the lock instead of failing. **[D/O]** After a
  few seconds, say so on stderr. **[R]**
- **TXN-3** Each message add, remove, or tag change is atomic, including thread
  links, ghosts and revision. **[D]**
- **TXN-4** Commit every `database.autocommit` transactions and at exit. **[D]**
  Atomic does not mean durable: a crash may lose recent transactions, but never
  leaves partial ones. **[D]**
- **TXN-5** `tag`, `restore` and `insert` MUST be durable before exiting
  0. **[R]**
- **TXN-6** On schema upgrade, first write a gzipped dump to
  `database.backup_dir`, then migrate in a transaction. Refuse to open a newer
  schema. **[D for the dump; R]**
- **TXN-8** Interactive writes MUST NOT wait for a long job. Target: `tag` during
  a bulk `new` or `reindex` finishes in under 250 ms at the 95th
  percentile. **[R, deviation]** notmuch 0.38.3 made `tag` wait for the whole of
  `new` (27 to 30 s in our test) **[O]**.
- **TXN-9** `new` and `reindex` check about every 20 ms whether another writer is
  waiting. If so, they commit and give up the lock. Otherwise they keep large
  batches. `restore` and `compact` may hold the lock throughout. **[R]**
- **TXN-10** Writers queue on a pair of lock files: take `next`, take `write`,
  release `next`. SQLite's own busy-retry is not fair, so a long job could keep
  retaking the lock. **[R]**
- **TXN-11** Start every write transaction with `BEGIN IMMEDIATE`. Without it, a
  transaction that reads first and then writes can fail if another writer commits
  in between, and no timeout helps. **[R]**
- **TXN-12** After retaking the lock, reload anything cached from the database:
  thread and revision counters, thread merges, directory state. **[R]**
- **TXN-13** Files may be renamed, added or removed while `new` runs. A file that
  vanished after the scan is retried on the next run, never treated as fatal, and
  MUST NOT drop the message's tags if it only moved. **[R]**
- **TXN-14** An error in the writer MUST stop the parser threads and exit
  non-zero, never hang. **[R; the spike hung this way]**
- **TXN-7** Create the database directory 0700. Observed 0755. **[R/O]**
  Files are 0600. If the directory has both setgid and group write, it is meant
  to be shared: then they are 0660, whatever the umask. Without setgid, a file
  would belong to the group of whoever creates it, so group write alone is not
  enough. **[R]**

---

## 13. Encryption and signatures

Milestone M5. Until then: tag `signed`/`encrypted`, show the MIME structure, and
index no ciphertext.

- **CRY-1** Support PGP/MIME and S/MIME by running `gpg` and `gpgsm` with a
  working agent. Do not implement cryptography. **[D for agent use; R]**
- **CRY-2** Never prompt during `new` or `insert` under `auto` or
  `false`. **[D: no secret-key access]**

**Decryption policy when indexing [D]**

| | false | auto (default) | nostash | true |
|---|---|---|---|---|
| Use a stashed session key | | ✓ | ✓ | ✓ |
| Use secret keys | | | ✓ | ✓ |
| Stash new session keys | | | | ✓ |
| Delete stashed keys on reindex | ✓ | | | |

`show` takes `false | auto | true | stash`. `stash` also reindexes the cleartext.

- **CRY-3** Properties: `session-key=<algo>:<HEX>`;
  `index.decryption=success|failure` (both possible at once);
  `index.repaired=skip-protected-headers-legacy-display|mixedup`. **[D]**
- **CRY-4** Protected headers: once decrypted, use the inner Subject for indexing
  and display, and report the outer one in `crypto.decrypted.header-mask`.
  Observed: `"header-mask": {"Subject": "..."}`. **[D/O]**
- **CRY-5** `search` shows the inner subject only when the cleartext was
  indexed. **[O]**
- **CRY-6** Removing cleartext from the index MUST remove it from disk after
  `compact`. Document that filesystem snapshots may still hold it. **[D for the
  workflow; R]**
- **CRY-7** Indexed cleartext and session keys are as sensitive as the mail. The
  docs MUST say so, and dumps with properties contain session keys. **[D]**
- **CRY-8** Never mark content outside the signed part as signed. **[R]**

---

## 14. `notmuch git` (optional) **[D]**

Stores tags in a bare git repository for sharing. Each tag is an empty file:

```
FORMAT                                                 # contains the version, 1
tags/<h1>/<h2>/<encoded-id>/<encoded-tag>
```

- `h1` and `h2` are one byte each of the blake2b hex digest of the message ID.
  The documentation's path layout is ambiguous about the slash after `h2`, and
  about which digest bytes and size are used. Check against a real repository.
- Encoding keeps alphanumerics and `+-_@=.,:`; others become `%xx`.
- Version 0 is `tags/<id>/<tag>`, read-only support.
- Subcommands: `archive checkout clone commit fetch help init log merge pull push status`.
- `checkout` and `commit` refuse to change more than `git.safe_fraction` of
  messages without `--force`.
- Repository: `--git-dir`, `$NOTMUCH_GIT_DIR`, `git.path`, then
  `$XDG_DATA_HOME/notmuch/<profile>/git`.
- Prefix: `--tag-prefix`, `$NOTMUCH_GIT_PREFIX`, `git.tag_prefix`, then empty.

**Recommendation:** skip it. The existing Python tool only drives the notmuch
CLI in principle, so it may work unmodified; test that first.

---

## 15. Quirks and deviations

### 15.1 Quirks to decide on

| # | Reference behavior | Recommendation |
|---|---|---|
| Q1 | Infix `subject:run` and `from:` are not stemmed | **Stem them [U].** Matches the docs and sexp. Returns more results, never fewer |
| Q2 | `tag:a tag:b` means OR | Keep. Documented |
| Q3 | A leading `-term` is ignored: `-tag:inbox` returned *everything* | **Fix [U].** Treat as NOT. Dangerous with `tag` |
| Q4 | Unknown `foo:` prefix is searched as text | Keep, and warn |
| Q5 | `2025-02-28+02:00` reads the zone as a time | Keep; unusual |

### 15.2 Reference bugs not to copy

| # | Observed on 0.38.3 | We do |
|---|---|---|
| B1 | `config set k a 'c;d'` (several values, one containing `;`) writes a file that every later command rejects | Refuse such values, or escape them so they read back. A *single* value `'x;y'` is read back as a two-item list; keep that |
| B2 | A broken symlink aborts the scan: no removals, no hooks, every run | NEW-12 |
| B3 | Deleting one duplicate leaves its text searchable | IDX-17 |
| B4 | Reply runs MIME parts together on one line | RPL-11 |
| B5 | Sexp queries ignore trailing expressions | SXP-6 |
| B6 | An excess `--part` succeeds silently | SHW-8 |
| B8 | Reply drops `References` when the original has only `In-Reply-To` | Use `In-Reply-To` as RFC 5322 says |
| B7 | The SHA-1 for over-long Message-IDs includes the string's trailing NUL byte | DAT-7: store the full ID. DAT-8 keeps migration working |

---

## 16. Structured output

JSON and sexp carry the same data. The current version is **5**. Every version
from 1 to 5 MUST be accepted. **[D; observed range 1–5]**

**Version history [D]:** v1 first; v2 adds `thread_summary.query`; v3 makes
`filename` a list and adds `content-disposition`; v4 replaces the signature
error bitmask with flags and adds `crypto`; v5 adds sorting to `show`, with no
schema change.

**Sexp mapping [D]:** objects are property lists with `:key`; lists are `(…)`;
true is `t`; false and null are `nil`.

- **FMT-1** Output is always valid UTF-8. Replace invalid bytes. **[D/R]**
- **FMT-2** No matches produces `[]` or `()`, never empty output. **[O for JSON]**
- **FMT-3** Key order MUST follow the examples below, for clients that diff
  output. **[R]**

```
# show
thread_set  = [thread*]
thread      = [thread_node*]
thread_node = [message|null, [thread_node*]]     # null: unmatched and not entire-thread

message = { id, match: bool, excluded: bool, filename: [string*],
            timestamp: int, date_relative: string, tags: [string*],
            duplicate: int, body?: [part], crypto: crypto, headers: headers }

headers = { Subject, From, To?, Cc?, Bcc?, Reply-To?, Date, <extra>* }

part = { id: int, encstatus?, sigstatus?, content-type,
         content-disposition?, content-id?, filename?, content-charset?,
         content?, content-transfer-encoding?, content-length? }
  # content is: [part*] for multipart/*
  #             [{headers, body: [part]}] for message/rfc822
  #             string for text leaves; omitted for others and for HTML
  # when omitted, content-length is the *encoded* length

crypto = { signed?:    { status: [signature*], encrypted?: bool, headers?: [name*] },
           decrypted?: { status: "full"|"partial", header-mask?: {name: string|null} } }

encstatus = [{ status: "good"|"bad" }]
signature = { status: "good"|"bad"|"error"|"unknown",
              fingerprint?, created?, expires?, userid?, email?,   # good
              keyid?, errors? }                                    # otherwise
errors    = { key-revoked? key-expired? sig-expired? key-missing? alg-unsupported?
              crl-missing? crl-too-old? bad-policy? sys-error? tofu-conflict? : bool }

# search
summary  = [{ thread, timestamp, date_relative, matched: int, total: int,
              authors, subject, query: [string|null, string|null], tags: [string*] }*]
threads | messages | files | tags = [string*]

# reply
reply = { reply-headers: { Subject, From, To?, Cc?, Bcc?, In-reply-to, References },
          original: message }
```

- **FMT-4** `query` holds two stable queries, for the matched and the unmatched
  messages, as space-joined `id:` terms: `["id:a1@x id:a2@x", null]`. **[D/O]**
  This relies on QRY-3 joining `id:` terms with OR.
- **FMT-5** `timestamp` in `summary` is the newest matched message, or the oldest
  with `oldest-first`. **[D]**
- **FMT-6** A missing `Date` header shows as
  `Thu, 01 Jan 1970 00:00:00 +0000`. **[O]** `Subject` and `From` are always
  present. **[D]**

The schema document marks `crypto.signed.encrypted` and `.headers` as required,
but they were absent in observed output. Treat them as optional. **[O]**

### 16.1 Testing **[R]**

1. **Differential harness.** Same corpus and commands through the reference
   binary and ours; compare stdout and exit code. Normalize UUIDs, thread IDs,
   and temp paths. This is the main acceptance gate. §15 is the allowed-difference
   list, kept as data.
2. **Golden vectors** for dates (§8.5), dump encoding, relative dates and
   filename flags.
3. **Property tests:** dump → restore → dump is identical; query print → parse
   is identical; indexing order does not change threads or search results.
4. **Crash tests:** kill `new`, `tag`, `insert` and `restore` at random points.
   Reopen, then check integrity and that no committed tag is lost.
   Also a **concurrency test:** run `new`, `tag`, `insert`, `search`, `dump` and
   file renames together. Check for no failures, no lost tags, and a final state
   equal to some serial order.
5. **Fuzzing:** MIME parser, both query parsers, dates, dump reader.
6. **Front-end smoke test:** notmuch-emacs against our binary.
7. **Every row in §15.2 gets a regression test.** Every harness difference is
   either our bug or a new row in §15; none may be left unexplained.
8. **Unsafe code** is confined to FFI bindings and forbidden in our own crates.
   Fuzzing runs in CI, not just once.

Corpus: synthetic messages for each rule here, plus a public list archive for
volume. Never commit private mail.

### 16.2 Performance

- **PRF-1** For every operation below, median time MUST be no worse than
  notmuch's, on the same machine, filesystem and corpus. **[U]**
- **PRF-2** Measure cold and warm cache, at 10k, 100k and 500k messages, with
  notmuch 0.40 and a freshly compacted index. **[R]**
- **PRF-3** CI fails on a regression over 10% against our own last
  release. **[R]**
- **PRF-4** Speed MUST NOT come from weaker durability than TXN-5 requires.
  Compare like with like: same fsync behavior on both sides. **[R]**

Operations: initial index; `new` with nothing changed; `new` with 100 added;
`count tag:inbox`; first 50 threads and all threads of `search tag:inbox`; phrase
search; `from:/regex/`; `thread:{…}`; `show` of a 200-message thread; tagging 1
and 10,000 messages; `dump`.

**Spike results, 2026-12-23.** Corpus: notmuch's performance corpus 0.5, 209,496
files. notmuch 0.38.3, not compacted. Warm cache unless noted. Both sides sync to
disk about 5 times per tag operation. Code: `docs/spikes/2026-12-23-fts5/`
(throwaway).

| Operation | notmuch | Spike |
|---|---|---|
| Initial index | 732 s | 128 s (1 parser thread), 119 s (8) |
| Index size | 2310 MB | 503 to 542 MB |
| `new`, 100 added: median / max of 40 | 422 / 662 ms | 83 / 164 ms, without the directory scan |
| `new`, nothing changed | 13.5 ms | 2.0 ms |
| Tag 1 message | 21.2 ms | 16.9 ms |
| Tag 10,000 messages | 21 to 22 s | 0.11 s |
| `count tag:inbox` | 39 ms | 12 ms |
| First 50 threads | 136 ms | 2.4 ms |
| Cold index: first 50 threads | 189 ms | 48 ms |
| Cold index: `count tag:inbox` | 58 to 69 ms | 118 ms; about 28 ms with integer tag IDs (table-only test) |

Limits: the spike omits parts of §5, so expect the real indexer to be slower. The
initial index was timed once per configuration at full size. Still to measure: notmuch 0.40, a
compacted notmuch index, cold mail files, 500k messages, and the other operations
listed above.

Concurrent use: 10,473 files being indexed while one process counts and another
tags in a loop.

| During indexing | notmuch | Spike with TXN-9 to TXN-11 |
|---|---|---|
| Count: median / max | 6 / 12 ms | 3 / 4 ms |
| Tag: median / max | one tag, 30,122 ms | 48 / 83 ms |
| Indexing time | 30.1 s | 5.7 s |

- **PRF-5** Store tags as integer IDs, and do not use mmap for long scans.
  Text tags with mmap lost the cold-cache count. **[R]**
- **PRF-6** SQLite's single writer is the bottleneck: about 104 of 128 s. Look
  there first; adding parser threads barely helps. **[O]**

## 17. Decisions

**D1 — Index engine.** Reading notmuch databases in place is not needed **[U]**,
so Xapian is out: it would bring the GPL and a C++ dependency for little gain.
*Decision: SQLite + FTS5, on the §16.2 results. Confidence: high.*

| Option | For | Against |
|---|---|---|
| **SQLite + FTS5** | One transaction covers text, tags, files and threads, which suits the "fewer bugs" goal. Tagging never touches the text index | One writer limits indexing speed. `ADJ` needs a post-filter; needs our own tokenizer |
| Tantivy + SQLite | Built for fast text indexing; native Rust | Two stores to keep consistent after a crash, which is a whole class of bugs |

Tantivy was not benchmarked, because FTS5 met the target. Reconsider it only if the
real indexer fails PRF-1 and tuning does not fix it.

**D2 — Language.** Rust **[U]**. The author will not review the code by hand, so the
checks in §16.1 are the only safety net and cannot be deferred.

- **Hot loop.** Our tokenizer and regex functions are called by SQLite, once per
  token or row. From Rust that is an ordinary C call. From Go each call crosses
  cgo, which costs far more, in exactly the hottest path.
- **Bugs: a small edge, not a deciding one.** Rust catches unhandled enum cases,
  nil dereferences, ignored errors and data races at compile time. But of the
  seven reference bugs in §15.2, six are logic errors that neither language
  prevents. The seventh (B7) is a C string mistake that both avoid. The testing
  in §16.1 matters far more than the language.
- **Parsing untrusted mail.** Slices into a mapped file avoid most allocation,
  and there is no garbage collector to feed during a large import.
- **Case for Go.** Faster to write and build, and the author's primary language. Most
  of the time in a typical command is I/O and SQLite, so Go could probably match
  notmuch on everything but bulk indexing.

**D3 — License.** Open. Nothing here forces the GPL.

**D4 — Quirks.** Q1 and Q3 are fixed **[U]**. Q2, Q4 and Q5 follow §15.1.

**D5 — Purpose.** Fewer bugs, and at least as fast **[U]**. See §0.3.

---

## 18. Known gaps

| # | Gap | How to close |
|---|---|---|
| G1 | Observations are from 0.38.3; the docs are for 0.40. 0.39 and 0.40 changes were taken from release notes | Run the harness against a 0.40 build |
| G2 | S/MIME, mixed-up MIME repair and nested encryption were read about, not run | Needs keys and samples |
| G3 | Interruption, upgrade and autocommit behavior: documented only | Crash tests |
| G4 | Exact `notmuch git` hash layout | Inspect a v1 repository |

---

## 19. Milestones **[R]**

| | Delivers | Done when |
|---|---|---|
| M0 (indexing spike done; rest open) | notmuch baseline; MIME parser spike; FTS5 indexing spike | Baseline recorded; a large real archive parses with no failures; FTS5 meets PRF-1 for bulk indexing, or D1 is revisited |
| M1 | Config, store, `new`, threading, `count`, `search`, exact prefixes, dump/restore | A notmuch dump restores and dumps back identically |
| M2 | Full infix queries, dates, exclusion, `tag` and maildir sync, hooks | Query and date vectors pass |
| M3 | `show`, `reply`, `address`, JSON/sexp v1–v5 | notmuch-emacs can read and tag |
| M4 | `insert`, `reindex`, `compact`, sexp queries, `setup` | Differential harness clean except §15 |
| M5 | Crypto | Signed and encrypted samples match |

---

## Appendix A. Reference index layout **[O]**

For reference tooling only; we do not adopt it. Xapian glass database, schema
version 3.

**Term prefixes**

| Prefix | Field | Prefix | Field |
|---|---|---|---|
| `T` | type: `mail`, `ghost` | `XFROM` | from |
| `Q` | message ID | `XTO` | to |
| `G` | thread ID | `XSUBJECT` | subject |
| `K` | tag | `XATTACHMENT` | attachment |
| `P` | path, including `/**` forms | `XMIMETYPE` | mimetype |
| `XFOLDER:` | folder | `XPROPERTY` | `key=value` |
| `XREFERENCE` | each reference | `XU<Name>:` | user header |
| `XREPLYTO` | chosen parent | `Z…` | stemmed form of any text term |
| `XDIRECTORY` | directory path | `XFDIRENTRY` | `<dir-docid>:<basename>` |
| `XDDIRENTRY` | `<parent-docid>:<name>` | *(none)* | body |

**Value slots:** 0 timestamp (directory mtime on directory records), 1 message
ID, 2 from, 3 subject, 4 lastmod.

**Metadata:** `version`, `features`, `last_thread_id`, `C<key>` for config.

## Appendix B. Sources

- Man pages, 0.40: <https://notmuchmail.org/doc/latest/> — `notmuch(1)` and all
  subcommands, `notmuch-hooks(5)`, `notmuch-properties(7)`,
  `notmuch-search-terms(7)`, `notmuch-sexp-queries(7)`
- Output schema: `devel/schemata` (v5), from the notmuch repository
- API documentation: `notmuch.h`, libnotmuch 5.6 (0.38.3)
- Release notes 0.1–0.40: <https://notmuchmail.org/news/> and the packaged `NEWS`
- Wiki: excluding, special-tags, searching, performance
- Binary: Ubuntu 24.04 `notmuch 0.38.3-1ubuntu2`, unpacked and not installed
