# Changelog

Notable changes to taguru. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions
follow [SemVer](https://semver.org/) (pre-1.0: minor bumps may break).
Entries that change an on-disk format or a response shape say so.

## [Unreleased]

## [0.14.1] - 2027-01-02

A patch release of seven fixes, six of them for replication. When the
last shipping cycle of a graceful stop failed, a writer started elsewhere
against the bucket is now refused as after a crash, instead of serving
without the writes that were not shipped (#1323). A context deleted and
created again under the same id no longer mixes with the deleted one in
the bucket (#1519). `serve --replica` started on a directory that another
process uses leaves it as it is (#1322), and
`taguru_replication_lag_records` no longer reads too low in the cases
below (#1516, #1523). With or without replication, a single failed fsync
after a schema PUT no longer leaves a data directory that the next start
refuses (#1319). The on-disk and bucket formats, the HTTP response shapes
and `PROMPT_VERSION` are unchanged, and the SDKs change only in version.

Before you upgrade:

- Coming from 0.13.1 or older, read the 0.14.0 section first. It says
  what to upgrade before the writer.
- The manifests under `deploy/` in the `v0.14.1` tag still pin the 0.14.0
  image. Set every `taguru` image to 0.14.1, and replace any 0.14.0
  digest, before you apply them.
- **Replication: a writer started elsewhere can now be refused after a
  graceful stop** of a 0.14.1 server, when the last shipping cycle failed
  or kept a change back, or when the server was stopped before its
  hydration had finished. As after a crash, this holds without
  `--take-over` until the stopped server's last heartbeat is 300 seconds
  old. A writer started elsewhere later, or with `--take-over`, serves
  without what was not shipped.
- **Replication: one case is still not refused** (#1542). A server can
  take writes before it has claimed the bucket, and keeps retrying when
  the claim fails, for example because the bucket cannot be reached or
  refuses writes. When it ends before a claim succeeds, the bucket still
  shows the clean stop of the run before, and a writer started elsewhere
  serves without those writes.

In both cases, start again on the same data directory, wait until the
server has shipped, and stop it gracefully before you move the writer.
Everything is in the bucket once `gen-<number>/retired` exists under
`TAGURU_REPLICATE_URL`, where the number is the one in the last
`replication generation claimed` line of that run, zero-padded to 20
digits. Without that line or that object, do not move the writer yet.

### Fixed

- `taguru_replication_lag_records` no longer leaves out records that were
  saved into a context's snapshot before the lag of its log was first
  measured, once the running writer has shipped an older snapshot of that
  context (#1516). During a bucket outage the metric could stay too low,
  down to 0, while acknowledged records existed only on the writer's disk.
  The same holds for a context that is deleted and created again under the
  same id while the server runs. Shipping itself was not affected.
- `taguru_replication_lag_records` no longer reads 0 in two more cases
  (#1523), both while the bucket cannot be read or shipping does not work.
  One is a context deleted and created again under the same id whose log
  begins with the very records the deleted one had shipped, as when the
  same import runs again. The other is a context created since the start
  whose log was emptied into its snapshot before the lag was first
  measured, while no manifest of the bucket had been read yet. Shipping
  itself was not affected. In return the metric can read too high: when
  the answer to the first manifest of a running writer is lost although
  the manifest reached the bucket, the records of contexts created since
  the start show as lag until the next manifest lands. A writer that is
  fenced or loses its claim before that shows them until it stops.
- With replication, a context that is deleted and created again under the
  same id while the server runs no longer shares a manifest with the
  deleted one (#1519). When both happened around a shipping cycle, a
  restore or a replica could replay graph records or passages of the
  deleted context into the new one, until a later cycle succeeded. Only
  an import that names the id and derived ids use an id again. The bucket
  now keeps the state it last held of such a context until the next cycle.
- `serve --replica` takes the lock on its data directory before it changes
  anything in it (#1322). Started on a directory that another taguru process
  was using, it wrote `.taguru.replication` and replaced or removed files
  there from the bucket, and was refused only afterwards. It is now refused
  first and leaves the directory as it is. A writer already took the lock
  first.
- With replication, a save no longer empties the local graph log of a
  context that was deleted and created again under the same id while the
  server runs, on the strength of what the deleted context had shipped
  (#1522). No record was lost, because the saved snapshot held them, but
  the bucket could then catch up only through the whole snapshot. The log
  now waits until its own records are in the bucket, up to the usual
  64 MiB, or half of `TAGURU_WAL_MAX_BYTES` when that is smaller.
- With replication, a graceful stop no longer marks its generation as
  cleanly stopped when the last shipping cycle failed or kept a change
  back, or when the generation has no manifest yet because hydration from
  the bucket had not finished (#1323). The mark let a writer started
  elsewhere against the bucket begin without `--take-over` and serve
  without the acknowledged writes that never shipped. Such a start is now
  refused as after a crash, until 300 seconds have passed since the
  stopped server's last heartbeat reached the bucket, and the stopping
  server logs a warning. This also holds for a server that is stopped
  while it still hydrates and took no writes. A restart on the same
  directory is not affected, and ships what is missing.
- A failed fsync of the data directory right after a schema PUT, a context
  rename or a context metadata update wrote its file no longer leaves the
  running server and the disk disagreeing (#1319). The call answered with
  an error and the server kept the previous state, but the new file stayed
  on disk. After such a schema PUT the schema file and the digest recorded
  for it differed, so the next start refused the data directory; after a
  rename or a metadata update the next start served the value whose write
  had been reported as failed. The previous file is now put back. When
  that fails as well, a schema PUT goes forward instead and succeeds once
  both new files are written and the directory is synced; only when that
  sync fails too does the new schema stay in effect behind an error, which
  the server logs. A sidecar that a rename or a metadata update could not
  put back is written again when the server stops. A PUT of the schema
  already installed, and a rename to the name a context already has, now
  write the sidecar again and sync the directory before they succeed, so
  that sending the same request again after such an error repairs the
  disk.

## [0.14.0] - 2026-12-31

A minor release of fixes, most of them against lost or stuck data. With
replication, a takeover, a restart, a recreated bucket or a writer that
dies while it ships no longer loses acknowledged writes in the cases
listed under **Fixed**. A write-ahead or passage log at its cap no longer
refuses writes for ever (#1295, #1462), `taguru export` no longer
replaces or deletes backups that a restricted key cannot see (#1281,
#1396), and embedding vectors already paid for survive a failed refresh
or save (#1296, #1467). The LangChain connectors read text in DOCX, PPTX
and HTML files that they used to drop or run together. The HTTP contract
version is unchanged.

Before you upgrade:

- **Replication: upgrade read replicas, and any host that runs `taguru
  restore`, before the writer.** The bucket format changes (#1277):
  0.13.1 and older cannot restore, or boot from, a generation this
  release ships, and a 0.13.1 replica that is already running fails
  reads until it is upgraded. This release reads the older ones. One
  `kubectl apply` of `deploy/kustomize/overlays/replicas` does not keep
  this order; follow [the upgrade
  steps](https://github.com/t0k0sh1/taguru/tree/f1c41169903a054549798a6f4abb51f342922471/deploy/kustomize#upgrading-a-writer-with-read-replicas).
  The writer's credentials now need delete permission after every flush.
  **Do not apply the manifests under `deploy/` from the `v0.14.0` tag as
  they are**: they still pin the 0.13.1 image, and put a writer or
  replica that already runs 0.14.0 back on it. Take them from [commit
  `f1c41169`](https://github.com/t0k0sh1/taguru/tree/f1c41169903a054549798a6f4abb51f342922471/deploy),
  or set every `taguru` image to 0.14.0 and replace any 0.13.1 digest.
- **Some starts are now refused** instead of dropping data or serving
  without authentication: on a directory with writes the bucket lacks
  beside another writer's data (#1476, #1480, #1491), with `--replica` on
  a writer's directory during an outage (#1399), on an empty directory
  that cannot claim the bucket (#1388), and with credentials that are not
  valid UTF-8 (#1286). Where local data is at stake, save it with `taguru
  export` before you pass `--take-over`.
- **The next `taguru extract` extracts every segment again**, which costs
  model calls: `PROMPT_VERSION` moves from 11 to 12 (#1300), and for
  `--redact` runs the rule set moves from `redact4` to `redact5` (#1299).
  The parser versions of several LangChain connectors move too, so
  checkpointed documents of those types are read again.
- **Requests that used to pass are refused**: the SDKs, the commands and
  `taguru-mcp` no longer follow an HTTP redirect (#1309), and an evidence
  origin over 1024 bytes answers 400 (#1313).

### Security

- The SDKs, the `taguru` commands that talk to a running server
  (`--url`, `taguru health`) and `taguru-mcp` no longer follow an HTTP
  redirect, and no longer take a 3xx answer for a success. Behind a proxy
  that redirects, for example from http to https or to a login page, a
  request could leave for an address the configured URL did not name, and
  a failed call could look like a success: the TypeScript SDK, the
  commands and `taguru-mcp` followed a 301, 302 or 303 and sent a write
  again as a GET, so `storePassages` resolved although nothing was
  stored; the Python SDK's `health()` passed, `metrics()` returned the
  proxy's page and `export_to_file()` replaced a good backup with it;
  `taguru health` exited 0 when the redirect led to any page that answers
  200. The request now stops at the redirect. The SDKs raise
  `UnexpectedStatusError` with the `Location` in its message, the
  commands print `answered 302` and exit 1, and `taguru-mcp` fails the
  tool call with `HTTP 302`. This also ends what a redirect let through
  until now: reads in the TypeScript SDK, the commands and `taguru-mcp`
  (which now starts with its bundled protocol text), a 307 or 308 that
  the TypeScript SDK followed with the write intact, and every redirect
  on an `httpx` client passed to the Python SDK with
  `follow_redirects=True`. Point `base_url`, `--url` or `TAGURU_URL` at
  the address the server itself answers on (#1309).
- The TypeScript `DocxConnector`, `PptxConnector` and `XlsxConnector` no
  longer read the members of an embedded archive as members of the
  package. They found members by scanning for local file headers, so a
  `.docx`, `.pptx` or `.xlsx` written as a stream that held another Office
  file uncompressed gave the text of that attachment in place of the
  document's, without a diagnostic, while the Python connectors read the
  document. Both languages now take the members from the package's central
  directory, as Python's `zipfile` does, and refuse the same malformed
  packages as `corrupt` before any part is parsed, also when the document
  never refers to the member at fault. That is new in Python too, for
  packages it used to read, among them: an entry or member that is
  encrypted or holds patched data, overlaps what follows it, is named
  differently by its local header, shares its local header with another
  entry, has another size or CRC-32 than its entry declares, a deflate
  stream that does not end, a NUL in its name or a unicode-path extra
  field that renames it; and a ZIP64 end record that is not directly in
  front of its locator, which includes a ZIP64 package with data in front
  of it. In TypeScript a
  package without ZIP64 records and with data in front of its first member
  now reads as in Python, an XLSX whose member names differ only in case
  is read from the one listed last, as in Python, and `fflate` is no
  longer needed: it is dropped from the peer dependencies and the
  connectors unzip with `node:zlib`. The three connectors' parser versions
  moved in both languages, so a checkpointed Office file is read again
  (#1306).
- A request value can no longer add a line to the log. The default text
  format wrote line breaks as they came, so a key with write access could
  put one in, for example, the `source_id` of a retraction and forge a
  `taguru::audit` line that names another key and another `context`. In
  the text format, control characters, the Unicode line and paragraph
  separators and the characters that reorder text are now written as
  escapes (`\n`, `\u{1b}`, `\u{202e}`), so every log event of the
  server, the router, `taguru-mcp` and the offline commands is one line,
  including Taguru's own messages that span several lines. Other
  characters, among them non-ASCII text, quotes and backslashes, are
  logged as before, and so is everything under
  `TAGURU_LOG_FORMAT=json` (#1287).
- One caller's passage or community search can no longer replace the
  result others get. A `semantic_floor` beyond the range of a 32-bit
  float, for example `1e39`, was searched as 1.0 (a large negative one as
  0) but cached under the key of the same search without a floor. Until
  the next write to the passages or settings, or an eviction, everyone
  who sent that search without a floor got the other request's result.
  `taguru router` dropped such a floor instead of forwarding it. The
  value is now clamped to [0, 1] when the request is read, before it
  reaches the cache or a shard (#1289).
- A context-scoped key can no longer change a `group` that came to reach a
  `context` outside its grant while the request ran. `POST /import` judged
  its `group` records once, before the first source, and wrote them after
  the last one, so a member another key added in between was removed and
  the import answered 200. The records are now judged again under the lock
  that writes them. The import then answers 403 `forbidden`, applies no
  `group` record and leaves the added member in place; the sources and
  schema records before it stay, and `integrity` and `durable_batches` say
  so. Creating, updating, renaming and deleting a `group` had the same gap
  for a much shorter time and are now judged under that lock too. Behind
  `taguru router` each shard judges the members it holds, so a member
  added during the request stays, but shards written before the refusing
  one keep their part of the write (#1288).
- `taguru extract --redact` and `taguru import --refuse-sensitive` no
  longer miss sensitive content in common forms, which went to the model
  or into the store without a warning. Both now find an address, phone
  number or key written directly next to Japanese text, a credential or
  `Authorization` header under a quoted key (`{"password": "…"}`), a URL
  password without a user name (`redis://:…@host`), and a card number or
  個人番号 next to other digit groups. A quoted credential is masked
  to its closing quote or the end of the line; before,
  `password = "two words"` was counted as redacted while the second word
  stayed in the text. A token written as the user name of a URL is masked
  too. The rule set is now `redact5`, so the next `--redact` run extracts
  every document again. In a `--redact-rules` file, write `(?-u:\b)`
  instead of `\b` where a value can touch Japanese text (#1299).

### Fixed

- A server that hydrates from the bucket while another writer still ships to
  it no longer combines files of one context from two states of the bucket.
  After a schema change in that moment, every load of the context was refused
  with `digest does not match what its context recorded`, and a writer refused
  to start again on that directory. After a flush, a writer could keep the
  newer graph without the log that follows it, and so miss writes the bucket
  held. When a file turns out to be replaced, the server now takes the whole
  context, its sidecar included, from the newer state; a description, name or
  other setting changed locally in the meantime is kept. On a writer, such a
  context can refuse requests until the background hydration has taken it over;
  `GET /contexts/{id}/schema` then answers 500 for a context without a schema,
  not 404 `no_schema`.
  The local `.hydrating` marker files gain two optional fields (#1392).
- A context whose write-ahead log is at or over `TAGURU_WAL_MAX_BYTES`
  when the server starts takes writes again. After a period of failing
  flushes, or when the cap was lowered, every write to it, retractions
  included, was refused with "the image has been failing to flush", also
  on a healthy disk: only a write made the flusher save a context, and the
  refusal came before that, so the log never shrank, and neither
  `POST /flush` nor another restart helped. The first write now saves the
  image and empties the log before the cap is judged, and is refused only
  when that fails; the periodic flush then retries, and `/health` reports
  a failed save (#1295).
- A context whose passage log is at or over
  `TAGURU_PASSAGES_WAL_MAX_BYTES` takes passages and annotations again.
  After a period of failing compactions, or when the cap was lowered, every
  passage store and annotation was refused with "compaction failing", also
  on a healthy disk and after a restart: only an accepted write compacted
  the log, and the refusal came before that. Such a write now compacts the
  log before the cap is judged, and is refused only when that fails; later
  writes try again, at most every 30 seconds (#1462).
- A write-ahead log left over from before a restart no longer keeps a
  context at its `storage_bytes` quota. When the image and the log
  together reached the quota but the image alone did not, every write that
  grows the context (associations, aliases, passages, annotations, imports)
  was refused with 507 `storage_full` until a retraction or a compaction;
  `POST /flush` and another restart did not help. The first such write now
  saves the image and empties the log before the quota is judged; with
  replication on, it does so once the log has reached the bucket. When
  that fails, the write is refused and the periodic flush retries;
  `/health` reports a failed image save, not a log that could not be
  emptied. A passage log that keeps a context at the quota is compacted
  before the quota is judged in the same way, whether or not the server was
  restarted. Until the next attempt, growing writes are refused: after a
  failed compaction, and for a snapshot over 4 MiB, there is at most one
  every 30 seconds (#1463).
- A server killed while it writes its first `.taguru.replication` on an
  empty directory now takes its state from the bucket when it starts
  again. The temporary file the kill left behind (`.taguru.tmp…`) counted
  as data, so the restart took the directory for one with its own state:
  it served no `context` and no OAuth grants, and shipped that as the
  newest generation, which a later failover or `taguru restore` then got.
  A `--replica` refused to start on such a directory (#1406).
- A server whose data directory is the root of a freshly formatted ext4
  volume now takes its state from the bucket. The empty `lost+found`
  directory of the volume counted as data, so the first start served no
  `context` and shipped that as the newest generation, which a later
  failover or `taguru restore` then got. A `--replica` refused to start on
  such a volume, and `taguru restore --out` refused to restore into it.
  An empty `lost+found`, or one the server may not read, no longer counts;
  one with recovered files in it still does (#1461).
- Stored vectors are no longer overwritten or bought again because a
  refresh failed or their file could not be read for a moment. A refresh
  under a new model name or vector width that bought nothing, for
  example because the name was wrong or the provider unreachable,
  replaced the stored vectors with an empty set; with
  `TAGURU_EMBED_AUTO=1` this happened in the file, and putting the name
  back paid for every paragraph again. The stored vectors now stay until
  the refresh has bought at least one new one. A refresh that cannot
  read the stored vectors now fails and buys nothing, where it used to
  buy every row again; the read is tried again after 30 seconds, and the
  automatic refresh then catches up. The error names the file: when it
  stays unreadable, restore it, or delete it to embed everything again.
  `GET /contexts/{id}/embeddings` on a context that a start from the
  bucket had not fetched yet reported no vectors, kept search lexical
  after the files had arrived and made the next refresh buy everything;
  it now fetches the context first, as other reads do. A passage search
  that ran while the vectors could not be read says so in `plan` instead
  of claiming that none exist, its span outcome is `unreadable`, and its
  answer is no longer cached; the same goes for a search whose query and
  stored vectors differ in width. `POST
  /contexts/{id}/embeddings/refresh` now embeds the passages also when
  the glosses fail, and still answers with the error (#1296).
- `taguru import --url` no longer fails with `Broken pipe` where it
  should halve a request the server's body cap refuses. The server
  invited the body of every import (`100 Continue`), read it up to
  `TAGURU_MAX_BODY_BYTES`, answered 413 and closed the connection on the
  rest. A request far over the cap was then still being written when the
  connection closed, the command took the failed write for a lost
  connection without reading the answer, printed `connection lost after
  request 0/1` and exited 1, although every source would have fitted a
  smaller request; a request only a little over the cap was halved as
  documented. Whether the write failed depended on how much of the
  request the operating system buffered, so the same import could
  succeed on one run and fail on the next. Both sides changed. The
  server now answers 413 to a `POST /import` that waits for
  `100 Continue`, as `taguru import --url` sends it, as soon as its
  `Content-Length` is over the cap, so the body is not invited and a
  client that waits for the answer does not upload it; a request sent
  without `Expect` is read up to the cap as before. The commands that
  talk to a
  running server now read the answer the server sent when writing a
  request fails, so the 413 of an older server is halved as well, also
  when the connection closes inside the 413's body; when no answer
  arrived the failed write is reported as before and nothing is sent
  again. Over HTTPS the answer cannot be read after a failed write, so
  there the fix is the server's (#1454).
- `taguru import --url` no longer fails on a group that comes before
  the child group it names. The group records were packed into requests
  in file order, and the server judges the groups of each request as a
  set of their own: when a request ended between a group and its child,
  the sources landed, the group was refused with 404 (`names child group
  …, which neither exists nor rides this stream`) and the command exited
  1, on every rerun as well, while the offline import of the same files
  succeeded. Restoring a full export larger than one request could hit
  this: it holds one file per group, named by the group's id, so a
  parent often comes before its child. The group records of a run now
  travel in one request, judged as one set as the offline import judges
  them: the last request when they fit beside what it carries, otherwise
  one of their own, which makes one request more. Only group records of
  more than 4 MiB, or of a size the server's body cap refuses (413), are
  split, each group behind the child groups it names and otherwise in
  file order; the groups are then reported in the order they were sent.
  Requests without group records are unchanged (#1330).
- `taguru router`: a shard that accepts connections but never answers
  no longer turns searches over several shards into `408`. The first
  `POST /recall`, `/query` or `/sources/search` naming a context on such
  a shard waited the whole request budget for it and answered the
  labeled partial; every later one first asked the shards where that
  context lives, waited the whole budget for the silent shard and
  answered `408` with nothing from the healthy shards, and so did an
  import into a healthy shard. Now every shard of a fan-out is given
  nine tenths of the time the request has left, and a shard asked where
  a context lives a quarter of it, so a search the other shards can
  answer gets the partial with the silent shard under `unreached` (its
  `error` ends in `no answer within <seconds>s`). A shard that let such a question time out
  is not asked again for as long as that wait took: meanwhile fan-outs
  label it `unreached` at once (`gave an earlier probe no answer, not
  asked again yet`) and an import or a search that needs only the other
  shards is not held up. A write to a context whose shard the router
  does not know, and that only the silent shard could hold, answers `502
  shard_unreachable` and is sent nowhere, and a group write that finds a
  shard in that state is refused the same way before any shard applies
  it. A request whose own question found the shard in that state treats
  it so to its end, unless the shard answers a later question of that
  request. The router remembers which shard holds a context only when every
  shard answered the question; while a shard cannot be asked, a context
  the router has not placed yet is asked for on every request, and a
  second copy on that shard is the `409` as soon as it answers. When
  one shard says it holds such a context and another gives no answer,
  searches and other reads go to the shard that holds it, and a write
  or an import is refused with `502 shard_unreachable`, because the
  silent shard may hold a second copy. An id line in the route map
  naming the holder, or an owner the router already remembers, lets the
  write through. The destination of `promote` (`into`) is not checked,
  as before. Such a write used to succeed, or answer `409`, when the
  slow shard answered within the whole budget. `GET /contexts`, `GET
  /groups` and `POST /flush` through the router
  give each shard nine tenths of the budget too, and answer when it is
  spent. A shard that refuses connections is handled as before. No
  response shape changed (#1333, #1496).
- A dry run of an import or a promotion (`POST /import?dry_run=true`,
  `POST /contexts/{id}/promote?dry_run=true`, `taguru import --url
  --dry-run`) judges each source against what the sources before it in
  the same request would leave behind. Under a `strict` schema it judged
  every source against the stored graph alone: a stream whose first
  source types a concept and whose second states a fact that type does
  not allow previewed clean, and the real import was refused at the
  second source with the first one applied; a stream whose first source
  corrects a stored type was refused by the preview and accepted by the
  import. The schema check of a preview now sees the types earlier
  sources assert, the aliases they declare and the sources they replace,
  and a `warn` schema counts the same violations in both. `taguru import --url --dry-run`
  over more than one request also failed with 404 on every request after
  the one that creates a context, where the real import succeeds; later
  requests of a dry run now find it and the report counts it as created
  once. No request or response shape changed (#1329).
- A dry run now also knows the aliases that earlier sources of the stream
  declare. Two sources that declare one alias for different names
  previewed clean and the import answered `409 conflict`; an alias onto
  an alias an earlier source declares was refused by the preview and
  accepted by the import (#1329).
- `taguru import --url --dry-run` of a stream that takes more than one
  request (4 MiB each) judges a source against the sources of the earlier
  requests too. A type stated in an earlier request was ignored under a
  `strict` schema, and an export over one request whose aliases sit on
  its last source was refused with `the canonical spelling is not
  interned` although the restore succeeds. Each later request of a dry
  run now repeats the earlier sources of the contexts it touches, without
  their passages and other text the verdict does not depend on, and the
  report leaves the repeated ones out. When they no longer fit into a
  request, which a stream of several MiB of facts for one context
  reaches, the dry run stops with `cannot preview the rest of this run`
  and exits 1 where it used to go on without them. The requests of the
  real import and the `/import` API are unchanged (#1329).
- Compacting a context (`POST /contexts/{id}/compact`, `taguru compact`)
  no longer changes the weight sums of its associations. The rebuild
  wrote each association's mean weight times its count where the context
  held the sum itself, and for some weights the product is not the sum:
  assertions of 0.5, 0.5 and 0.8 hold 1.8, and compaction stored
  1.7999999999999998. The knowledge was the same, but the fingerprints of
  communities and of contested associations are taken over that sum, so
  after a compaction `taguru communities` summarized the affected
  communities and their ancestors again and `taguru consolidation` judged
  the affected candidates again, although nothing had been written. The
  rebuild now carries the stored sum over bit for bit, and a retraction
  after it leaves the same weights as one without it. Dropping a
  retracted association could move fingerprints too: the rebuild numbered
  concepts and labels in the order the remaining associations name them,
  the community partition breaks ties by that order, and so a compaction
  could put a concept into another community. The concepts and labels
  that remain now keep their order. The image format is unchanged. A
  context that an earlier version compacted keeps the sums and the order
  that version stored: its fingerprints changed once then and stay as
  they are now (#1328).
- `taguru consolidation` judges every candidate a check reports. It took
  the audit's default page, the first 100 candidates of each check, and
  never read `total`: with more than 100 candidates in one check the rest
  was not judged on any run while the ranking stood, the next run reused
  the same 100 and printed `judgments up to date`, and `--dry-run`
  reported the same cut. The run now asks for the largest page (1,000) and
  lists a check that holds more page by page, so its counts are the
  audit's totals; a run over many candidates makes one model call for
  each, as before for the first 100. If the number of candidates listed
  does not come out at the check's `total`, because they changed on the
  way, or the server is too old to page them, the run exits 1 and says
  how many it listed, before judging anything. Judgments are
  imported 100 to a request, which keeps a large run inside the server's
  request budget. For this, `POST /contexts/{id}/consolidation/audit`
  takes an optional `after` (`{merge?, contradiction?, staleness?}`, also
  on the MCP tool `audit_consolidation` and in both SDKs): a check given
  `""`, then the `fingerprint` of the last candidate received, answers its
  candidates in ascending fingerprint order past that point; walked until
  a page comes back empty, every candidate is reached and one whose
  evidence holds still is served exactly once however the ranking moves
  between pages. A request without
  `after` answers as before (#1326).
- `taguru consolidation` keeps the judgments a run has paid for. One
  reply that was not the required JSON, or one model call that failed
  after its retries, ended the run before anything was imported: every
  judgment made until then was lost and made again on the next run, and
  a candidate whose reply was never usable stopped the command for good.
  Judgments are now imported as the run goes, 99 and the manifest to a
  request, so an interrupted run keeps every request it finished. A
  candidate whose reply is not the required JSON, or whose model call
  fails after its retries, is named on stderr by check and fingerprint,
  is not stored, and is asked again on the next run, while the other
  candidates are judged and stored. Three candidates in a row whose call
  fails for a reason other than the request's content (wrong credentials,
  a provider that is down or keeps answering 429 or 5xx, a timeout; a
  400, 413 or 422 does not count) stop the run there, with what was
  judged before it stored. In both cases the summary line counts what is
  open (`judged 4 (4 apply, 0 dismiss), 0 reused, 1 failed`, and
  `… 1 left unjudged` after a stop), and the run exits 1; `judgments up
  to date` is printed only when nothing is left, and a run in which every
  candidate is judged prints what it printed before. Over a stored manifest that
  is incomparable (another detector, an earlier format revision) the run
  now withdraws every stored judgment before it judges, not only those of
  checks it was not asked for, since the first request already writes the
  current manifest (#1327).
- The circuit breaker in front of the embedding provider, and the one in
  front of the reranker, no longer open on outcomes that say nothing about
  the provider. An answer that refuses one request's content (HTTP 400, 413
  or 422, for example a query longer than the provider accepts) counted as
  a failed provider call, so three such queries in a row took the vector
  lane and the semantic resolve tier away from every context and key for
  30 seconds. A call that the request's own budget cut short counted too,
  so with `TAGURU_EMBED_PARALLEL` of 3 or more one embedding refresh that
  ran out of budget opened the breaker by itself, although the provider
  had answered every chunk before. A 400, 413 or 422 now leaves the breaker
  as it was: it neither counts as a failure nor clears the failures counted
  before it, and a half-open probe answered that way leaves the next call
  to probe. A call cut by the request's budget counts only when no other
  call got a usable answer while it was waiting, so a provider that answers
  nobody is still found, also when the request budget is shorter than
  `TAGURU_EMBED_TIMEOUT_SECS`; calls cut with no such answer in between,
  for example the first chunks of a refresh, or chunks that all started
  after the last answer had arrived, count as before. Two consequences: a
  provider that stops answering in the middle of a parallel refresh opens
  the breaker later than before, typically by two request budgets, and one
  that answers 400 to every request no longer opens it, so watch
  `taguru_embedding_requests_total{outcome="failed"}` and
  `taguru_rerank_outcomes_total` and not only the `_breaker_state` series.
  Every other failure counts as before: a connection that fails, the
  provider's own timeout, a 5xx, a 429, a 401, 403, 404 or 408, and a 200
  whose body cannot be used (#1315).
- `sync_object_storage`, `sync_references` and `watch_directory` (Python
  and TypeScript) no longer stop at the first document that cannot be
  ingested. A document the model would not extract (its attempts ran out, a
  refusal, the passage cap) or an import the server rejected raised out of
  the sync: the objects after it, the report, the deletion sweep and the
  inventory were skipped, a rerun stopped at the same document, and a watch
  ended. Such a document now counts one `failed` event carrying the error's
  message, it is not recorded as done, so the next run tries it again, it
  is never taken for a deleted object, and the run or the watch goes on.
  This covers an import the server rejects or times out on (400, 408, 409,
  413, 415, 422). The same holds for an object whose read fails in a way
  the store did not classify, and for object tags that cannot be read,
  which leave the object untagged. `AuthenticationError`,
  `PermissionDeniedError`, `NotFoundError` (the context is missing),
  `IncompatibleServerError`, `StorageFullError` and `UnexpectedStatusError`
  still raise at the first document. Any other error from the ingest (a
  rate limit, a 5xx, a transport failure, an exception from the model
  provider) fails its document too, and the fifth in a row, counting only
  documents that reached the ingest and with none imported in between, is
  raised instead of the first, so a server or
  provider that is down still ends the run. A document whose import was
  applied before a later step raised (the embedding refresh, for example)
  is `imported`, not `failed`: it is recorded as done, and its `imported`
  event carries a diagnostic naming the failure, as it now does when the
  embedding provider fails the refresh. Under `deletion_policy="mirror"`, a
  run against a context that does not exist yet returns its report instead
  of raising; a context that does not resolve still raises when the run
  detected a deletion, found a document unchanged or imported one. In
  Python, `S3ObjectStore` now
  raises `TransientStoreError` for a body cut off while it is read and for
  every connection failure, in `object_tags` too, and `GCSObjectStore` for
  a `RetryError`; these escaped as the library's own exceptions (#1302).
- The Python `FilesystemCheckpointStore` no longer keeps one open file
  per source. Each `save` or `append` for a new source opened a
  `<checkpoint-file>.lock` file and held it until `delete()` or
  `close()`, which no connector calls for the state it keeps per object,
  so a sync of a few hundred objects with one store ended in
  `Too many open files`: with a limit of 256, the 253rd source failed.
  The store now locks one byte per source in a single
  `.checkpoints.lock` file in its directory, so it holds one descriptor
  however many sources it handles. A second run on the same source is
  still refused with `CheckpointLockedError` until the first one deletes
  the source, closes or drops its store, or exits. The
  `<checkpoint-file>.lock` files of earlier versions (their names end in
  `.json.lock`) are no longer used and can be deleted; a run of an earlier version and a run of this
  one do not see each other's locks. Leave `.checkpoints.lock` in place,
  and do not open it from a process that uses the store: closing it
  releases that process's locks (#1303).
- `HtmlConnector` (Python and TypeScript) no longer runs words together
  across a line break, a rule or a block element. Inside a table cell and
  a heading, `<br>`, `<hr>`, `<p>`, `<div>`, list items and other block
  elements added nothing between the text on either side: `<td>100<br>200</td>`
  read `| 100200 |`, a number the page does not hold, two paragraphs in a
  cell read `TokyoOsaka`, and `<h1>Title<br>Sub</h1>` read `TitleSub`, in
  the paragraph, the `section` breadcrumb and the title. Each now adds
  one space, so a cell stays on its row's line and a heading on one line
  (`| 100 200 |`, `Title Sub`); `<sub>`, `<sup>`, `<a>`, `<span>` and
  other inline elements still add nothing (`H<sub>2</sub>O` reads `H2O`).
  In the body, `one<hr>two` read `onetwo`; a rule now ends the paragraph,
  as do `<summary>`, `<details>`, `<address>`, `<figure>`, lists, an
  article's own `<header>` and `<footer>`, table parts outside a table,
  and a dropped `<nav>`, `<aside>` or `<form>`, which joined the text
  before and after them. A block element dropped for `aria-hidden="true"`
  or a landmark `role` ends the paragraph too, and a `<br>` carrying one
  of them is a line break; with the `hidden` attribute neither separates
  anything in the body. Inside `<pre>` a block element starts a new
  line. A page that relied on these being joined gets more paragraphs, so
  the paragraph numbers of its locators and sections move. The parser
  version of both connectors moved to 1.3.0, so a connector checkpoint
  reads every `.html` file and URL again (#1308).
- The TypeScript `FilesystemCheckpointStore` no longer takes a lock file
  left by a run that is gone for a held lock because its PID is alive
  again. A run that exits without `close()` leaves its
  `<checkpoint-file>.lock` files behind, and only a dead PID made one
  stale: in a container whose process is always PID 1 the next run found
  its own PID in the file, and on a host any process that reused the PID
  had the same effect. Every `save` for that source then failed with
  `CheckpointLockedError`, which the ingester and the connectors only
  warn about or ignore, so nothing was checkpointed for that source
  again: not a document's extracted chunks, not a connector's parsed
  object, not the object inventory of `syncObjectStorage`. A lock file
  now also records when its holder started and which PID namespace
  (Linux) or host it ran in, and a run in that namespace or on that host
  takes it over at once when no running process has the PID or the
  process that has it started at another time. A restarted container is
  in the former one's namespace only when the kernel gives it the same
  namespace number again, which it does unless another container started
  in between. Another store instance in the same process and another
  live process still get `CheckpointLockedError`. From another host or
  container the holder's process cannot be seen (two containers that
  share a volume both run as PID 1), and on Windows its start time
  cannot be read. For those cases every store that holds a lock now
  keeps one `.<id>.alive` file in the checkpoint directory and refreshes
  it every 5 seconds, and a lock is taken over once neither it nor its
  holder's `.alive` file has been written for 30 seconds; `save` is still
  refused until then, for example in a pod that replaces a crashed one
  within that time. This relies on the hosts' clocks agreeing to within
  that span, and a holder whose event loop is blocked for more than 30
  seconds can lose its locks to a run on another host. `close()` removes
  the `.alive` file, and so does the takeover of a lock its store left
  behind. Runs that take one leftover lock over at the same moment
  exclude each other through a `<lock-file>.takeover` file and no longer
  both get it, except after a crash in the middle of a takeover. The
  lock file's format changed: the PID is still its first line, so
  earlier releases read it as before, followed by a line of JSON. A lock
  file of an earlier release (a PID alone) is taken over when no running
  process has the PID or the process that has it started after the file
  was written, which also takes it from an earlier release still running
  as the same PID in another container; where the start time cannot be
  read (Windows), a live PID still holds it, and deleting the `.lock`
  file by hand clears it
  (#1304).
- The TypeScript SDK now sends requests under any positive `timeout`. A
  value whose milliseconds are not a whole number in binary, such as
  16.1 or 2.01 (71 of the two-decimal values up to 60), made every call
  throw `TransportError: The value of "delay" is out of range`, as did
  `Infinity` and anything above 4,294,967.295 seconds; between
  2,147,483.648 and that, the request was given up after one millisecond. The
  timeout is now rounded to the millisecond, at least one. Both SDKs
  read the option the same way: zero, a negative value and NaN are
  refused when the client is built (`RangeError` in TypeScript,
  `ValueError` in Python) instead of failing every request, and a value
  above 2,147,483 seconds (about 24.8 days), `Infinity` or `inf`
  included, counts as 2,147,483; the sync Python client raised
  `OverflowError` on `inf` and on values from about 292 years up. A
  `Retry-After` or a `waitUntilReady` / `wait_until_ready` interval above
  that limit is waited as 2,147,483 seconds, where the TypeScript SDK
  retried after one millisecond and the sync Python client raised
  `OverflowError` from about 292 years up. In the TypeScript SDK a
  `timeout` or an `interval` that is not a number, such as the string
  `"30"`, now throws `TypeError`; it was read as a number before.
  `waitUntilReady` / `wait_until_ready` refuse a NaN `timeout`, which
  polled without end, and a negative or NaN `interval`. They now end at
  `timeout` in both SDKs: the pause between probes is cut to the time
  left, so `timeout` 5 with `interval` 10 probes at the start and at 5
  seconds and gives up there, where it probed again at 10 seconds and
  gave up then (#1310).
- `DocxConnector` and `PptxConnector`, in Python and TypeScript, no longer
  drop text that sits inside a wrapper, without a diagnostic. A `.docx`
  whose amount was a tracked insertion read `Total:` where Word shows
  `Total: 500 yen`. Both now read, where it stands, the text of a tracked
  insertion and of the place a tracked move went to, of a content control
  (around paragraphs, tables, rows, cells or part of a paragraph, so a form
  built from content controls is read), of a simple field such as a
  cross-reference, and of a smart tag, custom XML and a bidirectional run.
  A `.pptx` shape, table or chart that PowerPoint writes inside
  `mc:AlternateContent`, as it does for a text box holding an equation, is
  read, also when it is the slide's title, inside a group or in the notes.
  The text is the final document's: a tracked deletion and the place a
  tracked move came from are not read, a table row marked as deleted is no
  longer read, and of `mc:AlternateContent` only the first choice is read,
  or the fallback when there is no choice, as for flow diagrams (ADR 0064),
  so text that both alternatives hold comes once. A
  content control that shows its placeholder gives the placeholder text,
  and a table of contents, a cover page or a bibliography that Word keeps
  in a content control is now part of the text. A
  `.docx` whose body holds run text (`w:t`) the walk still does not reach,
  such as a ruby annotation with its base text, now names
  `unrecognized markup` in its `partial_extraction` diagnostic; a document
  that reads completely gets no new diagnostic. An equation is still
  neither read nor named. In Python, a column of more than about 990
  vertically merged cells no longer makes the document `corrupt`, a
  `.docx` whose table text alone is over the passage cap is
  `content_too_large` before that text is built, and a slide with a
  `p:contentPart` (ink) right in its shape tree reads, as in TypeScript,
  where it was `corrupt`; one in the notes no longer hides them. The
  parser versions moved
  (`DocxConnector` to 1.6.0 in Python and 1.14.0 in TypeScript,
  `PptxConnector` to 1.9.0 and 1.15.0), so a checkpointed `.docx` or
  `.pptx` is read again (#1307).
- The TypeScript `DocxConnector` now reads the text of hyperlinks. It took
  a paragraph's text from its plain runs only, so the visible text of
  every link was missing from the paragraph, the table cell or the
  heading around it, and a paragraph or heading that was only a link was
  missing altogether, without a diagnostic.
  The Python connector read them. Both now give the visible text of a
  link that is a direct part of its paragraph, where it stands; the
  link's target is not part of the text, as before in Python. The TypeScript connector's parser version moved to 1.13.0,
  so a checkpointed `.docx` is read again by the TypeScript connector;
  Python's output and parser version are unchanged (#1305).
- Community detection now ends on every graph. On some small, ordinary
  graphs whose weights are not exact in binary, such as 0.8 or 0.9, a
  concept tied between two communities moved back and forth for ever:
  rounding made each side look better by one unit in the last place in
  turn. `GET /contexts/{id}/communities` then used a core until the
  request deadline and answered 408 on every call, so
  `taguru communities` could not process the `context`, and writes to it
  waited meanwhile. Such a graph now answers 200 with one of the tied
  partitions, the same one on every run; their modularity differs only
  by rounding. A level stops soon after it returns to a state it was in
  before, and after 1024 sweeps at the latest. An analysis that
  ended before gives the same communities, ids and fingerprints as
  before, so stored community artifacts stay current and the algorithm
  stamp stays `louvain-cc/1`; only an analysis that needed more than
  1024 sweeps of one level would differ. No response shape changes
  (#1294).
- Passage reads now count against `TAGURU_CACHE_BYTES`. A passage search,
  its explanation, a cross-`context` or community search, a source lookup,
  a citation and the other reads of stored passages loaded a `context`'s
  passage text, search index and paragraph vectors without running the
  eviction, so under search-only traffic resident memory grew with the
  number of `contexts` searched (19.6 MB under a 4 MB budget after
  searching 12 `contexts`) until a graph read or write ran it. Such a read
  did not mark its `context` as recently used either, so a `context` that
  was only searched was evicted as if idle. Now each of these reads that
  reaches the stored passages (an answer from the retrieval cache does
  not) marks its `context` as used and evicts the least recently used unpinned
  `contexts` once the budget is exceeded, as a recall does; a passage or
  annotation write does the same without waiting for the periodic sweep.
  A server whose searched `contexts` do not fit the budget together now
  reloads an evicted one on its next search, which takes longer than a
  search of a resident one; raise `TAGURU_CACHE_BYTES` or pin the
  `contexts` to avoid that. No response shape, status code or metric name
  changes (#1297).
- A passage search no longer keeps missing a source that was stored
  while another store to the same `context` was running. The cached page
  of a search that ran between the two stores could be served until the
  next passage, annotation or settings write to that `context`, or until
  the cache dropped the page, also to the client that had stored the
  source. A retraction that overlapped a store could leave a cached page
  with too few hits in the same way. The key of a cached passage search,
  cross-`context` search or community search now changes each time the
  search index takes in a store or a retraction. No response shape or
  status code changes, and the `revision` counters in `GET /contexts`
  count as before (#1293).
- `GET /contexts/{id}/changes` reports `source_retracted` only once the
  source's passage is gone. The event appeared as soon as the source's
  associations were withdrawn, before its passage was removed, so a
  client that read the source again on the event (`POST
  /contexts/{id}/sources/lookup`, a passage search) could still get the
  retracted text, and no later event told it to read again: a mirror
  built that way kept the text. A follower now sees the event a moment
  later, after the passage has left the store and the search index, and
  still exactly one event per retraction. Two cases keep the old order.
  When the passage cannot be removed after the associations were
  withdrawn, the event is still reported, the passage stays readable,
  and the retraction that removes it later reports `source_retracted`
  again. An import that replaces a source that had associations reports
  `source_retracted` while the old passage is still stored and
  `source_stored` once the new one has replaced it; if that store fails,
  the old passage stays until the import is retried. A client that asks
  for `/changes` only after a `revision` counter in `GET /contexts` moved
  should know that `revision.graph` moves when the associations are
  withdrawn, which is now shortly before the event appears. No response
  shape or status code changes (#1318).
- Paging no longer repeats or skips matches that share a weight. The
  server read some numbers one unit in the last place away from their
  text, about one in ten of those with seventeen significant digits, such
  as the averaged weight 0.39999999999999997. A page resumed from such an
  `after` cursor then either returned the same matches again on every
  page or ended early and left the rest out, while `total` stayed right.
  This affected `recall`, `query`, the coverage, drift and schema audits
  and their MCP tools. `taguru router` also changed such weights in the
  pages it merged, so its matches could carry a weight no shard holds.
  Numbers are now read exactly everywhere: requests, the router,
  `taguru-mcp`, import streams and the write-ahead log. Responses and the
  cursor keep their shape, and a cursor taken from a server before this
  release continues correctly. A cursor taken through an older router can
  carry a changed weight: the first page resumed from it may repeat or
  skip the matches tied on that weight once, and the pages after it are
  right. Behind a router the fix needs the shards upgraded as well
  (#1292).
- A `context`'s description, pin, `dice_floor` or `semantic_floor` changed
  while a flush was writing that `context`'s image is no longer lost at the
  next restart. The flush wrote the settings file from the values it had
  read before the change, so the server answered with the new value while
  the disk went back to the old one until the next write of that file
  (#1290).
- Approving a remote MCP client on the OAuth consent page now returns the
  browser to the client. Chrome and Safari's engine apply the page's
  `form-action 'self'` to the redirect that follows the form, so they
  cancelled it: a code was issued but the client never received it, and
  the connection could not be completed. A browser now gets a short page
  that takes it to the client's registered address, which also works for
  an IPv6 loopback address and for a callback that redirects to another
  site or app. The page's `Content-Security-Policy` is unchanged. A caller
  whose `Accept` header does not name `text/html` still gets the `303`
  (#1284).
- A writer that boots from the bucket no longer drops writes another
  writer shipped while it was starting. It chose the bucket's newest
  complete generation, and claimed the bucket only later, in the
  background. What the former writer shipped in between, a first baseline
  included, was missing from the new writer and from every later failover
  and `taguru restore`. A start on an empty directory, or one that takes
  over from another writer, now claims the bucket before it serves, and
  hydrates again if the bucket moved up to that claim. The claim keeps the
  former writer from starting another shipping cycle; one it had already
  begun can still publish afterwards, and that part is not taken over. If
  the bucket cannot be claimed within 30 seconds, a directory that found
  nothing to hydrate now refuses to start, and a hydrated one still starts
  and retries. If another writer has shipped by then, it reports
  `replication FENCED` instead of replacing that writer's data, and the
  next start needs `--take-over` to give up the changes it accepted. A
  restart of the bucket's current writer still serves first and claims in
  the background; that claim is now refused in the same way when another
  writer has completed a baseline meanwhile. `--replica` refuses a
  directory that served without a claim instead of deleting its changes. A
  writer's data directory that another process has locked is now refused
  before any file in it changes. On-disk format: the optional field `before_serving`
  inside `pending_claim` in `.taguru.replication` (#1388).
- One file that cannot ship no longer stops replication for every
  `context`. A corrupt line in one log, an unreadable local file or one
  object the store always refuses ended each shipping cycle, so the
  bucket's manifest and the writer's heartbeat went stale and, once the
  heartbeat had aged out, another writer could take the bucket over
  without `--take-over`. Every other `context` now keeps shipping, and
  the affected one stays in the bucket as it last shipped whole. The log
  names each file. Unreadable or corrupt local files and failed fence
  checks now count in `taguru_replication_errors_total`, records that
  cannot ship show in the lag metrics, and
  `taguru_replication_last_success_timestamp_seconds` advances only when
  a cycle held nothing back. Files that cannot be inspected are no
  longer taken for deleted and dropped from the bucket. After a restart
  with such a file, the new generation used to stay unrestorable until
  someone repaired it, so a restore or failover yielded the state from
  before the restart for every `context`. It now waits 60 seconds (or
  until the shutdown) and then takes over the affected `context` from the
  newest older generation that holds it whole; one no generation holds is
  left out. The writer's log says which. The bucket's manifest names such
  contexts in the new optional field `held_back`, which older versions
  ignore. A read replica reports them as behind in
  `taguru_replica_behind_seconds` until the writer can ship them again,
  and `taguru restore` and a writer that takes over warn about them
  (#1298).
- A writer that boots on an empty directory from the bucket, for example
  after a failover, now accepts the OAuth clients the former writer had
  connected. It read `oauth.json` before the bucket's copy had landed, so
  it rejected every connected client, and its next registration or token
  grant overwrote the copy, first on disk and then in the bucket. A
  directory that is brought up to date from the bucket at boot was
  affected the same way. Deleting `oauth.json` to revoke all grants
  therefore no longer has an effect when the next start is on an empty
  directory: delete it in the current writer's own directory, start the
  writer there again, and wait until it logs `replication baseline
  complete` (#1285).
- A former writer that comes back after another writer took over no longer
  loses the first passages or associations a `context` ever received. If
  they were written while the bucket was away, or just before the writer
  was lost, the bucket listed the `context` without a log for them, and
  the restart deleted the local log as a file the bucket does not know,
  although the writes had been acknowledged. Such a log is now judged like
  any other local log: it is replayed when it provably continues what the
  bucket holds, and otherwise moved to `set-aside-logs/` with a warning. A
  replica still serves only what the bucket holds (#1387).
- `POST /contexts/{id}/evidence` (and the `assemble_evidence` MCP tool
  and SDK calls behind it) now holds each origin to the 1024-byte cap a
  `resolve` cue has. The cap on `resolve` exists because the entry sweep
  tests every stored spelling against the cue with no deadline check in
  between; evidence assembly ran the same sweep per origin and checked
  only how many origins there were. With 20,000 names and a 5 s request
  timeout, one origin of 4 MiB kept a request thread and the `context`'s
  read lock for 3.4 s, and one of 7 MiB for 5.9 s before the timeout was
  answered. **Behavior change**: a request with an origin over 1024
  bytes, which used to be answered slowly, is now refused whole with
  `400` `invalid_argument` before anything is resolved; the message names
  the origin by position (`the cue in origins[2] is 1200 bytes, over the
  1024-byte cap`). Send a long question as `text_fallback_query` and
  keep `origins` to names. `taguru evaluate --assembly` sends a case's
  `query` as the origin when the case has no `cues`, so such a case with
  a `query` over 1024 bytes now fails its evidence lane; give it `cues`
  (#1313).
- `taguru serve` no longer starts without authentication when
  `TAGURU_API_TOKEN` or `TAGURU_API_TOKENS` holds a value that is not
  valid UTF-8. Such a value was read as unset, so every request was
  accepted without a key, and with `TAGURU_KEY_GRANTS` every restricted
  key had full rights. The server now refuses to start and names the
  variable, never its value; `TAGURU_CONTEXT_QUOTAS` is held to the same.
  `taguru router` refuses such a key, grant or `TAGURU_PUBLIC_URL` as it
  refuses a readable one. The commands that call a server, the stdio
  bridge and `taguru extract` refuse to run with such a key instead of
  sending requests without it, or with another key from
  `TAGURU_API_TOKENS`; the bridge also refuses such a `TAGURU_URL`, which
  sent the key to `127.0.0.1:8248`. With such a `TAGURU_EMBED_API_KEY` or
  `TAGURU_RERANK_API_KEY` the server starts with that provider off and a
  warning. `TAGURU_EXTRACT_REDACT` is refused instead of leaving redaction
  off, and `TAGURU_CONFIG` and `TAGURU_EXTRACT_REDACT_RULES` now accept a
  path that is not valid UTF-8 (#1286).
- A writer killed while it was claiming the bucket no longer takes its own
  claim for another writer's. A start claims the next generation in the
  bucket and then records it in the data directory. If the process died in
  between, or the record could not be written, the next start refused with
  "a live writer may still own it" for up to 300 seconds, and could later
  delete or roll back acknowledged writes the bucket did not hold. The
  directory now records the claim before it makes it, and recognises it by
  an id. A server that cannot write its data directory retries the claim
  instead of making one it cannot record, so it does not replicate until
  then. On-disk and bucket format: the optional fields `pending_claim` in
  `.taguru.replication` and `claim_id` in the `fence/` objects; older
  versions ignore both (#1377).
- `taguru export` no longer replaces a backup that it cannot stand in for;
  it used to do so and exit 0. With a key whose grant lists `contexts`, a
  full export replaced the complete `{id}.group.jsonl` by a record without
  the members the key cannot see, and importing it shrank the `group`. An
  older file that lists such a member is now kept and reported as `kept`.
  And when `sake.jsonl` held the backup of another `context` named `sake`,
  an export of a second one replaced it: with such a key, and with any key
  or offline when the `context` was named by id. The second one is now
  written to `sake.{id}.jsonl`, and `sake.jsonl` is replaced only once its
  `context` is confirmed to be deleted or has a newer backup from the same
  run. A script that reads `{name}.jsonl` after such an export gets the
  other `context` (#1396).
- A group file that `taguru export --url` keeps, because it lists a
  `context` the key cannot see, no longer lists `contexts` that the server
  confirms to be deleted, and its child `groups` become the current ones.
  The same export removed the files of deleted entries, and older child
  `groups` could close a cycle with the newer records, so an import of the
  directory into an empty server refused every `group`. The other members,
  the name and the description stay as they were, and the changes are
  reported. If the server gives no clear answer about a member, its listing
  left out a current child `group`, or the file cannot be edited safely, it
  stays unchanged and the export exits 1
  (#1470, #1473).
- A full `taguru export --url` with a key whose grant lists `contexts` no
  longer deletes the backups of `contexts` outside that grant. It took
  every `context` missing from its listing for deleted, removed the file
  an earlier export had left, and exited 0. A leftover file is now removed
  only after the server confirms that its `context` is gone. A file that
  may belong to a `context` the key cannot see is kept and reported as
  `kept`, and an export that cannot get an answer about a file keeps it
  and exits 1 (#1281).
- `langchain-taguru` (TypeScript): `HtmlConnector` now refuses a private or
  loopback destination written as an IPv6 literal, such as `http://[::1]/`
  or `http://[::ffff:127.0.0.1]/`, given directly or reached through a
  redirect. It used to fetch the page and return its text, although
  `http://127.0.0.1/` was refused. The Python connector was not affected
  (#1283).
- `taguru export` no longer loses backups when the output directory is on
  a filesystem that ignores letter case (the macOS default). After a
  `context` had been renamed from `live` to `Live`, a full export into the
  same directory removed the file it had just written, and two `contexts`
  named `Live` and `live` ended up in one file; both runs exited 0. The
  renamed `context`'s file is now kept, under the old spelling, and on
  such a filesystem `contexts` whose names differ only in case are
  written as `{name}.{id}.jsonl`, like `contexts` that share a name. File
  names on case-sensitive filesystems do not change. If an earlier version
  wrote the directory, export into it again. A full export in which a
  `context` fails also no longer removes the stream an earlier run left for
  that `context` under a former name (#1280).
- A former writer that comes back after another writer took over no
  longer replays its own unshipped writes on top of the other writer's
  data. Once a flush had emptied a shipped log, any local log passed for
  its continuation, so weights could add up wrongly, retracted data could
  return, and part of the tail vanished; passages were affected the same
  way. The local log is now replayed only when it provably continues what
  the bucket holds. Otherwise it is moved to `set-aside-logs/` in the
  data directory, with a warning that names the file; the same goes for
  a log that used to be overwritten because it had diverged. The server
  never reads, ships or deletes these files. They can contain data
  retracted since, so delete them once they are no longer needed. A
  directory that already mixed two histories is not repaired (#1276).
- A replica, or a server booting from the bucket, no longer keeps an old
  `context` image or passage snapshot when the bucket holds another one
  of the same length. Both files end in their own CRC-32C, which makes the
  CRC-32C of the whole file the same for any content, so the comparison
  with the bucket's manifest saw only the length. A replica went on
  serving an old weight, and a former writer coming back after a takeover
  kept its own image in place of the newer one. The manifest now also
  carries a SHA-256 for each published file. **On-disk format:** the new
  field is optional, and generations written without it still restore. A local copy of these files is not reused for
  such a generation: each is downloaded once after a start, and again
  when its object in the bucket changes.
- A writer restarted while it is still hydrating from the bucket no
  longer drops the `contexts` that had not landed yet. The restart took
  the directory for complete, served without them, and shipped a newest
  restorable generation that lacked them. It now fetches what is still
  missing and keeps every write accepted in the meantime. If the
  generation holding the missing `contexts` cannot be read, or
  `TAGURU_REPLICATE_URL` now names another bucket, the server refuses to
  start. The data directory gains one small `{id}.hydrating` file per
  `context` still to be fetched; these are never shipped. A
  directory already interrupted under an earlier version has no such
  files and is not repaired; its missing `contexts` remain in the
  bucket's older generation (#1274).
- A generation is no longer marked restorable while it lacks a `context`
  whose files arrived from the bucket just after the shipping cycle had
  listed the data directory (#1274).
- A writer with `TAGURU_REPLICATE_URL` set that never booted from the
  bucket is no longer treated as a cache of it. It refused to start
  while the bucket was unreachable, although it held all of its data,
  and when restarted after another writer had taken the bucket over it
  deleted every local file the bucket did not carry, acknowledged writes
  included. It now keeps its local data in both cases. Because that data
  would replace the newer writer's, contesting such a takeover always
  needs `--take-over` / `TAGURU_TAKEOVER=1`, even if the newer writer
  stopped cleanly. Without it the server refuses to start. If the bucket
  is unreachable at boot, the server serves its local data and retries
  its claim, counting `taguru_replication_errors_total`; once it reaches
  the bucket and finds the newer claim, it ships nothing and reports
  `taguru_replication_fenced`. A directory
  that was once hydrated from the bucket is still re-verified against
  it, and the "replication FENCED" log line now says so. If a boot from
  the bucket was cut off under an earlier version, let it finish before
  upgrading, or empty the directory: its record can look like that of
  such a writer (#1275).
- A writer that dies, is fenced or loses the bucket in the middle of a
  shipping cycle no longer leaves its newest generation unrestorable.
  Every flush replaced objects the bucket's manifest still described, and
  deleting a `context` removed them, before the manifest was refreshed.
  Until then `taguru restore` exited 1 and a boot from the bucket was
  refused or waited forever. A changed file is now uploaded beside the
  old one, and nothing is deleted while a manifest in the bucket may
  still name it. **The bucket format changes**: a published file moves
  from `gen-N/files/{name}` to `gen-N/files/{name}/{upload}`, a
  number that never repeats within a generation, and its manifest entry
  gains `upload`. Generations shipped by earlier versions
  still restore and hydrate, but earlier versions cannot read a
  generation shipped by this one, so upgrade read replicas, and any host
  that runs `taguru restore`, before the writer. A generation already
  caught in this state is not repaired; the next writer to boot from
  intact local data ships a new one. The shipper's credentials now need
  delete permission after every flush, not only after a deletion; without
  it every change still ships, but replaced objects pile up, and once a
  minute the server warns and counts a `taguru_replication_errors_total`.
  A `file://` bucket is now written with fsync (#1277).
- A schema update that lands during a shipping cycle no longer leaves a
  generation in the bucket that restores but cannot be served. The cycle
  could pair the new `{id}.meta.json` with the old schema file, or the
  other way round; `taguru restore` then exited 0, and `serve` refused the
  whole data directory because the schema digest did not match. The two
  files now ship only together. While they disagree on disk, the bucket
  keeps the last matching pair, other changes still ship, and the server
  logs a warning. If a `context` has no matching pair in the bucket yet,
  the generation's manifest waits for one, for at most a minute or until
  the server stops; after that the files ship as they are, so that one
  damaged `context` does not keep the others from being restorable. A
  generation that a lost writer already left in this state is not
  repaired (#1278).
- Passages stored while a shipping cycle runs no longer go missing from
  the bucket's newest generation. When nothing of a passage log had
  shipped since its last compaction, and it was compacted and written to
  again during the cycle, the bucket received the new records without the
  snapshot that holds the ones before them. If the writer was lost before
  its next cycle, `taguru restore` succeeded but the passages in between
  were gone, without a word. The snapshot now ships first. A generation
  that a lost writer already left in this state is not repaired (#1279).
- A writer that booted from the bucket and restarts before it could claim
  it, for example because the bucket can be read but not written, no
  longer discards what it accepted in the meantime. The restart
  re-verified the directory against the bucket: new `contexts` were
  deleted, renamed and deleted ones came back as they were. Local data is
  now kept as long as the bucket's newest complete generation is still
  exactly the one the directory hydrated from. If another writer has
  changed it since, the directory is re-verified as before. One case
  remains: if every `context` and `group` was deleted before the restart,
  the directory counts as empty and hydrates again. A directory hydrated
  by an earlier version is re-verified once more on its first restart.
  The local `.taguru.replication` file gains one optional field (#1379).
- Renaming or patching a `context` that a bucket boot has not fetched
  yet is no longer undone on disk when its files arrive (#1291).
- `langchain-taguru` (Python and TypeScript): an object-storage sync whose
  listing fails no longer treats every known object as deleted. One 503
  or an expired credential made that pass retract every source under
  `deletion_policy` `"retract"` and `"mirror"`, and count them all in
  `deleted_detected` under `"report"`. A failed listing now detects and
  retracts nothing, and the next complete listing is compared with the
  last good one (#1273).
- `langchain-taguru` (Python and TypeScript): an unreadable subdirectory
  of a `file://` store no longer makes a sync retract every source below
  it. `FileObjectStore.list` still yields everything it can read, then
  raises the new `IncompleteListingError` where it used to end normally;
  code that calls `list` itself has to handle that. The sync reports one
  `failed` event for each unreadable subdirectory and leaves the sources
  below it alone; everything else is imported and retracted as usual.
- A `group` write through the router that any shard would refuse for a
  missing grant is applied on no shard. A context-scoped key could
  delete, rename or change a `group` on the first shards although a
  later one, holding a member outside the grant, answered 403. Creating,
  patching, renaming and deleting now ask every shard for its verdict
  first, and a shard that is unreachable or answers an error then stops
  the write before it lands anywhere. With two or more shards, a write
  that involves a standing `group` costs each shard at least one more
  request (#1282).
- The router no longer forwards a `group` create or patch whose body it
  cannot read itself. A body with an unknown field nested past the JSON
  depth limit, or holding a lone surrogate or an out-of-range number,
  was applied on the first shard alone, past every other shard's grant
  check. It is refused with 400 `malformed_request` and applied nowhere
  (#1282).
- `taguru import --refuse-sensitive` also checks section labels,
  locators, tags and annotation bodies, offline and with `--url`. They
  went past the gate, so a source whose only secret or personal data sat
  in one of them was applied or sent without a word. A hit is named like
  the others: `batches[b].sections[s]`, `.locators[l].value`,
  `.tags[t]`, `.annotations[n]`. An annotation's `id` and `author` are
  not checked.
- `taguru import --refuse-sensitive` also checks a source file's header:
  its `id`, `create.name` and `create.description`. A context whose
  description carried a secret was created with it. The refusal prints
  an `id` or a name that is itself the hit masked, in `--json` too. A
  `--dry-run` of a v0.9.7 file refuses the same sources the import would
  when the context does not exist yet, not only the one carrying the
  `create` block.
- `taguru import --refuse-sensitive` also checks a `group` record's
  `name` and `description`, offline and with `--url`. A hit
  (`groups[g].description`) refuses that record, and `--json` lists it
  under a new `failed_groups` array of `{id, name, error}`, omitted when
  empty.
- An import or promotion refused partway reports how much of the source
  landed. When a later chunk of associations, the aliases or the
  annotations failed on the deadline, the WAL or the disk, the
  `import source refused` / `promote source refused` audit line said
  `ops_written=0` however many operations were already durable, and a
  WAL refusal answered "nothing was applied" although the source's old
  version was already retracted. The audit line now carries the real
  count, and the 500/408 message says whether the passage is stored and
  how many operations landed. Statuses and error codes are unchanged.
- The served protocol (`GET /protocol`), the MCP tool descriptions and
  the docs no longer tell an agent to update a document by retracting it
  first, which has deleted the document's annotations since 0.13.0. They
  now say to re-import it, and what to do with the notes when a key
  without the admin role has to retract.
- A `storage_bytes` quota no longer admits a write it should refuse with
  507 `storage_full` while content moves between files. A flush, a
  compaction or an eviction emptied a context's WAL before the check knew
  the new image's size, so usage could read as low as 0 until the flush
  of every other context was done. The passage log had the same gap when
  it was folded into its snapshot, lasting until the next flush. The
  per-context disk gauges (`taguru_context_disk_bytes`) dipped the same
  way, and on a replica the image and sidecar sizes stayed at their boot
  values; they now follow each tailed update.
- A writer that boots from its replication bucket onto an empty disk
  enforces `storage_bytes` from the first write. A context fetched on
  first use counted as 0 bytes until the next flush, so one already over
  its ceiling accepted writes. A failed fetch that another request's retry
  had already made good is dropped, so it neither leaves the check open
  nor refuses the context's passages for 30 seconds.
- A passage log whose truncation reached the disk but failed its fsync
  no longer counts its old size against the quota and the disk gauges.
- An offline `taguru import` exits 1 whenever restoring its `group`
  records fails. When the last record's file was in place but the fsync
  of its directory failed, the run printed the error and exited 0.
- `taguru extract` no longer panics, and `TaguruIngester` (Python and
  TypeScript) no longer sends table rows to the model without their
  paragraph label and header, when a paragraph larger than one chunk is
  cut where a line ends exactly at the room a piece has. The next piece
  began with that line's break; under a repeated table header this made
  a blank line, which the chunker reads as a paragraph boundary. The
  command exited 101 at `labeled_segment prefixes every block with its
  [N] label` and left the run's later files unprocessed; the SDKs sent
  the table's remaining rows as an unlabeled block, so facts and
  questions drawn from them had no paragraph to cite. It takes a row, or
  what earlier cuts left of one, exactly as long as the chunk size less
  the label and the header: about 24 KB with the default 24 KiB chunks.
  The piece after such a cut now opens with the next line, in a CRLF
  document too. The TypeScript package also keeps a U+FFFD character
  that ends exactly at a cut on the piece before it, as the command and
  the Python package do; it moved to the
  next piece. The chunks the model reads change for a document that has
  such a cut, so `PROMPT_VERSION` moves from 11 to 12 in all three:
  `taguru extract` re-extracts every segment on its next run, and an
  SDK checkpoint written before is not resumed. Stored passages and
  paragraph numbers do not change (#1300).
- The Python `TaguruIngester` ingests a document that contains U+2028
  (line separator), U+2029 (paragraph separator) or U+0085 (next line).
  With the default `include_passage=True` every such document failed
  with `ValueError: line 2: Unterminated string`, after its model calls
  had been made and on every retry: the check of the rendered batch
  split it with `str.splitlines()`, which also ends a line at these
  characters, so the passage line was cut inside its JSON string. The
  check now ends a line at `\n` only, as the server and the TypeScript
  package do. A fact or question that carried one of the characters
  failed the same way. Python also no longer drops a chunk made only of
  U+001C to U+001F, which the command and the TypeScript package send;
  such a chunk exists only when `chunk_bytes` is no larger than a
  paragraph label. Paragraphs, labels and chunks are otherwise
  unchanged, and so is `PROMPT_VERSION` (#1301).
- `POST /contexts/{id}/evidence` and `assemble_evidence` no longer spend
  time and memory that grow with the square of a contradiction group's
  size. Every member of a group was given a copy of every other member's
  id and serialized with that list to measure it, before the budget
  decided whether the group fits. With `activate_limit: 1000` on a
  concept that has 1,000 objects under one label and 200-byte names, one
  request took 0.37 s and left the server holding 294 MB. A member's size
  is now derived from the ids' own sizes, and the lists are built only
  for a group that is admitted; the same request takes under 0.01 s and
  leaves the server at 22 MB. The response is unchanged: the same items,
  `contradicts` lists, `bytes`, `estimated_tokens`, budget usage and
  omissions (#1314).
- `taguru router` no longer loses the first line of a route map
  (`TAGURU_ROUTE_MAP`) that was saved as UTF-8 with a byte order mark,
  as Notepad and other Windows editors do. The mark stayed on the first
  key, so the line was taken for a name no context has: contexts created
  under the name on that line went to the `*` fallback shard, or were
  refused when the map has none, an id on that line was not pinned to
  its shard, a `*` on that line was not the fallback, and a comment on
  that line refused the whole map or, when it held a `=` and a URL, was
  read as a name line. One mark at the start of the file is now skipped,
  at boot and on a reload, as it already is in a `--config` file. A
  U+FEFF anywhere else is still part of the line it is in (#1336).
- `serve --replica` no longer deletes writes that exist only in a
  writer's data directory. Started on such a directory while the bucket
  was unreachable, it served the directory and, once the bucket was back,
  replaced its files with the bucket's without checking whether the
  directory belonged to the bucket's newest writer. Started while the
  bucket held neither the directory's claim nor a newer one, because it
  was emptied, recreated or rolled back, it dropped the record of the
  claim and replaced the data with what the bucket held or received
  next. It now refuses to start in both cases and changes nothing. **During an outage, a directory last used by a writer can no
  longer be started as a replica**; once the bucket is reachable, a former
  writer's directory becomes a replica as before. A replica's own cache
  still starts during an outage (#1399).
- `serve` no longer deletes the data of a writer whose bucket was
  recreated or rolled back under the same URL. A directory that was once
  filled from the bucket, and whose own claim is newer than every claim
  the bucket holds, was taken for a cache of that bucket: the start
  deleted every `context` the bucket lacks and served the bucket's data.
  It now refuses to start and changes nothing. **Such a start now needs a
  decision**: save the data with `taguru export`, then start with
  `--take-over` / `TAGURU_TAKEOVER=1` to continue from the bucket. A
  start that keeps the local data is not refused: beside an empty bucket,
  beside one rolled back to exactly what the directory was filled from,
  and in a directory that never took its data from the bucket (#1476).
- `serve` and `serve --replica` no longer mistake another writer's claim
  for the directory's own when a bucket was recreated or rolled back under
  the same URL. Claims were compared by number only. Once another writer
  had claimed such a bucket often enough to pass the directory's number,
  the start deleted every `context` the bucket lacks; at the same number,
  `serve` superseded what the other writer had shipped. Both now refuse to
  start and change nothing. **Such a start of `serve` now needs a
  decision**, as in the entry above; in a directory that never took its
  data from the bucket, `--take-over` keeps the local data, as before. The
  directory's record `.taguru.replication` has a new optional field,
  `claim_id`, for this; older versions ignore it. A directory last claimed
  by an older version starts as before and is protected from its next
  claim on. If you delete an object under `fence/` in the bucket by hand,
  the directory that made that claim is refused too; only `serve` on a
  directory that never took its data from the bucket still starts, unless
  a newer claim is left there (#1480).
- A query used before the embedding provider changed its vector width
  behind the same model name finds the re-embedded vectors after the
  refresh. The server kept the query's old vector, so passage search and
  resolve went without their semantic lane for that wording, and reported
  that the stored vectors await a refresh, although they were current,
  until another new query reached the provider or the server restarted.
  A kept query vector is now embedded again when the stored vectors, or a
  refresh, show that the width has changed since (#1468).
- Embedding vectors whose save failed are no longer bought twice. When
  `.vectors.bin` or `.pvectors.bin` could not be written, for example on a
  full disk, the vectors were kept in memory only; an eviction or a restart
  dropped them, and the next refresh paid the provider for every row again.
  `POST /flush` and a clean shutdown now try the save again after the
  graphs are written, and so do the periodic flush and an eviction once the
  last attempt is 30 seconds old; automatic embedding still tries paragraph
  vectors at every flush. While it keeps failing, an eviction frees the
  rest of the context but keeps these vectors. They still count towards
  `TAGURU_CACHE_BYTES`, so other contexts are evicted earlier, and
  memory can stay over it when they alone exceed it. Each such eviction
  counts as `failed` in `taguru_cache_evictions_total`, and each failed
  save logs a warning. The vectors are still lost when the process ends
  before a save succeeds (#1467).
- A running server no longer overwrites another writer's data in a
  bucket that was recreated or rolled back under it. Before shipping it
  only asked whether a claim with a higher number existed. When another
  writer had claimed the server's own number meanwhile, the server's
  next manifest replaced that writer's, and a restore then yielded none
  of the other writer's data; when the server stopped, it also marked
  that writer's generation as cleanly stopped. It now also reads its own
  claim before it ships and again before it replaces the manifest or
  deletes, one small request each time, and stops shipping when the
  claim is gone or is another writer's, as it does after a newer claim:
  it keeps answering from its local data, and
  `taguru_replication_fenced` and the audit log report it. **If you
  empty or recreate the bucket of a running server, save what the bucket
  lacks with `taguru export`, then restart the server**; before, it went
  on shipping into an emptied bucket that `taguru restore` refused
  (#1483).
- With replication on, a `context`'s graph log that was still waiting to
  be shipped when its image was saved is now emptied by a later flush,
  once the bucket holds it. Before, nothing tried again until the next
  write or compaction, so the log of an idle `context` kept up to 64 MiB
  on disk and in its storage quota. A log that could not be truncated
  because of a disk error is also tried again (#1484).
- Changes made without `TAGURU_REPLICATE_URL` in a data directory that
  used a bucket before, as a replica or as a writer, are no longer
  deleted by the next start with it. When another writer's data was in
  the bucket by then, `serve` and `serve --replica` took such a
  directory for a cache and removed what the bucket lacked, without a
  question. The first change now marks the directory before it is
  acknowledged, also one made by an offline command such as `taguru
  import`. `serve` then refuses to replace the data and asks to save
  it with `taguru export` before `--take-over`, also when the other
  writer is still running, and `serve --replica` refuses the
  directory. A directory that was served for another bucket is marked
  at the start, until that bucket is claimed. Without
  `TAGURU_REPLICATE_URL`, a change fails and changes nothing when the
  mark cannot be written. Nothing is asked for a directory that was
  only read from, or when the bucket still holds exactly what the
  writer hydrated or shipped: its changes then ship as before. A
  directory whose last `context` and `group` were deleted still counts
  as empty and is filled from the bucket (#1400). Embeddings,
  compaction, usage counters and OAuth logins do not count as changes.
  On-disk format: the mark is the `pending_claim` in
  `.taguru.replication` that a server without a claim already writes;
  0.13.1 and older ignore it and still delete the changes (#1491).
- The replication lag metrics no longer stay at 0 while writes pile up
  unshipped. When a shipping cycle ended early, because the bucket did not
  answer the check whether the writer may still ship, or refused the
  heartbeat, the upload of another `context` or the manifest,
  `taguru_replication_lag_records` and `taguru_replication_lag_seconds`
  kept the values of an earlier cycle, normally 0, for the `context`s it
  had not reached. They also stood still for good once a newer writer had
  claimed the bucket or the writer's claim was gone. Both are now updated
  for every `context` during and after every cycle and after shipping has
  stopped, and a record counts as shipped only when the bucket's manifest
  names it. An alert on them can therefore fire during an outage and after
  `taguru_replication_fenced` turned 1, where it was silent before (#1492).
- The replication lag metrics are right from the start of a writer on.
  They were missing while it could not claim the bucket, and for good when
  another writer won that claim. Until the first manifest of the writer,
  records that the bucket already held could count as lag, and uploaded
  ones that a restore would lack did not. Now every `context` with a log on
  disk has the two metrics, and until that manifest a record counts as
  shipped when the newest complete generation in the bucket holds it.
  While the bucket cannot be read, every record in the local log counts,
  so the value can be too high until the bucket answers. It is shown as
  soon as a read has failed, or after 5 seconds without an answer. It can
  also stay too high after another writer won the claim and went on with
  the same log, and it is 0 for a `context` that was not loaded since the
  start and whose log is empty (#1502).

### Changed

- Dependencies: `fastembed` 8.1.0 (#1266), which moves to `tokenizers`
  1.0. The three multilingual local models embed as before. The two
  English ones, `all-minilm-l6-v2-q` and `bge-small-en-v1.5`, now split
  142 rare punctuation marks and symbols off as punctuation (for example
  U+061D, U+2E43 and Mongolian and Kawi marks), so a text holding one
  embeds slightly differently. Only contexts that use one of these two
  models and hold such text need their embeddings rebuilt.
- Dependencies: `tokio` 1.55.0 (#1270).

## [0.13.1] - 2026-12-19

A patch release of three fixes and the dependency updates the server
binary runs with. `taguru router` now accepts a valid API key on
`GET /protocol` and MCP `initialize` when the shards require one
(#1239); `taguru benchmark --redact` no longer writes digests of the
unredacted text and names the chunks its cells actually sent (#1241);
and `taguru extract --chunk-briefing` no longer drops, in Stage 2, a
name that Stage 1 accepted from the briefing block's segment lines
(#1238). A `--redact` benchmark results directory made before this
release is refused on resume when one of its segments had a redaction
(see **Fixed**). `tokio` 1.54.2 fixes runtime state left inconsistent
when a waker panics, and `tree-sitter` 0.27.3 carries upstream parser
fixes. The server's on-disk formats, HTTP response shapes and
`PROMPT_VERSION` are unchanged, and the SDKs change only in version.

### Fixed

- `taguru extract --chunk-briefing` keeps a name through the Stage 2
  cross-chunk correction when the chunk briefing block's segment lines
  are the only place it occurs (#1238). Stage 1 counts those lines as
  the segment's own text, but Stage 2 checked occurrence without the
  whole block, so it removed such an item as unattested and recorded
  it as removed. Both stages now check against the same text; a name
  that appears only in the cast, synopsis or known lines is still
  removed by both.
- `taguru router` forwards the caller's bearer when it fetches the MCP
  manual (#1239). With API keys on the shards, `GET /protocol` through
  the router always answered 401, even for a valid key, and MCP
  `initialize` handed out the router's own fallback manual, which
  leaves out the shards' embedding configuration. A valid key now
  reads the shards' manual both ways. A manual fetched with a key is
  not cached, so a caller without a key still gets the fallback.
- `taguru benchmark extract --redact` describes the text its cells
  extract (#1241). The segment dictionary was built from the files as
  written, so when placeholders changed how a segment splits into
  chunks, `attempt` rows in `runs/*.jsonl` named a chunk the cell never
  sent, and `manifest.json` and `runs/*.jsonl` carried SHA-256 digests
  of the unredacted text. The dictionary's digests, sizes and chunks
  now come from the masked text. A results directory made with
  `--redact` before this change is refused on resume as "the corpus has
  changed" when one of its segments had a redaction. A `--redact-rules`
  file that extract would refuse is now a usage error (exit `2`) before
  any cell starts; before, every cell started and failed on it.
  `taguru benchmark compare --with-text` masks each corpus file the
  same way before it checks the file against `manifest.json`, so on a
  `--redact` run `locator.text` in `differences.jsonl` quotes the
  placeholders the models saw. Before, it quoted the unredacted
  paragraph. A run made with `--redact-rules` needs the same file
  passed to compare's new `--redact-rules FILE`, and compare refuses a
  file whose SHA-256 differs from the one `manifest.json` records
  (exit `1`). `--redact-rules` without `--with-text` is a usage error
  (exit `2`), and on a run made without `--redact` it is refused
  (exit `1`).

## [0.13.0] - 2026-12-18

A minor release about reader annotations (#1208, ADR 0067): a note on a
stored source, or on one of its paragraphs, written without changing the
passage. Notes show up beside the text in citations, search hits,
`retrieve`, `assemble_evidence` and `sources/lookup`, travel through
exports, imports and promotion (ADR 0068), and are reported in the
change feed. Both SDKs and both LangChain retrievers expose them. These
are additive response changes, but the passage store and the export
stream gain new records. **Downgrade hazard**: an older binary refuses a
passage store or an export stream that holds annotation records (see
**Added**); a context that never had an annotation is unaffected.
`PROMPT_VERSION` and the connector parser versions are unchanged. See
**Fixed** for the storage-quota admission of import and promote (#1212).

### Added

- Reader annotations (#1208, ADR 0067): a note on a stored source, or on
  one of its paragraphs, written without changing the passage.
  `POST /contexts/{id}/annotations` (`{source_id, paragraph?, body}`,
  write role) adds one, `GET /contexts/{id}/annotations?source_id=`
  lists a source's notes, and `POST /contexts/{id}/annotations/delete`
  (`{annotation_id}`, write role) deletes one; the MCP tools are
  `annotate_passage`, `list_annotations` and `delete_annotation`. Each
  note records the hash of the text it was written against and reads
  back `stale: true` once that text changes. A re-import that brings a
  replacement passage keeps the notes; `retract_source`, an import that
  leaves no passage, and context deletion remove them; `promote` copies
  them. Both SDKs add `annotate_passage`,
  `list_annotations` and `delete_annotation` (`annotatePassage`,
  `listAnnotations`, `deleteAnnotation` in TypeScript) on a context, and
  their citation, search-hit and lookup types gain the `annotations`
  and `annotations_omitted` fields. Both LangChain `TaguruRetriever`s
  put them in every document's metadata as `annotations` (each note's
  `id`, `body`, `paragraph`, `author`, `stale` and `created_at`) and
  `annotations_omitted`, `[]` and `0` when there are none, leaving
  `page_content` the verbatim paragraph.
  Citations, search hits, `retrieve` and `assemble_evidence` show a
  paragraph's notes and its source's whole-source notes, and
  `sources/lookup`, which returns the whole source, shows all of the
  source's notes, paragraph and whole-source alike. They come in an
  `annotations` field beside the text (newest first, at most 10;
  `annotations_omitted` counts the rest), omitted when there are none;
  in `assemble_evidence` they count toward the budget.
  **On-disk format**: the passage log gains `annotate`/`unannotate` ops,
  its `retract` op gains a `keep_annotations` field (written as `true`
  when a re-import with a passage replaces a source; absent means
  `false`, which is what every earlier log meant), and a passage snapshot that holds annotations is written as
  `TAGURUS7`. **Downgrade hazard**: an older binary refuses, as
  corruption, a passage store whose log still holds one of those ops or
  whose snapshot holds annotations; a context that never had an
  annotation is unaffected.

- Exports carry reader annotations (ADR 0068). `taguru export` and
  `GET /contexts/{id}/export` write each source's annotations after its
  passage as `annotation` lines that keep the id, time, author and the
  hash of the annotated text, so a stale note stays stale after a
  restore. Import adds only the annotations whose id the context does
  not already hold, so a repeat import adds nothing and a note deleted
  after the export comes back. Each `POST /import` and `promote` batch
  row gains `annotations_stored`, which counts the notes added, and both
  SDKs' import and promote outcome types gain the field. Promotion
  carries annotations through the same lines and keeps a note the
  destination already holds under the same id. **Downgrade hazard**: an
  older binary refuses a stream that contains an annotation line, at
  that line; a context with no annotations exports the same stream as
  before.

- The change feed reports annotation changes (#1222). `GET
  /contexts/{id}/changes` gains an `annotations_changed{source_id}`
  event, emitted when a note is written, when a delete removes one, and
  when an import or promotion adds at least one; `retract_source` stays
  a single `source_retracted`. **Response shape**: a new `type` value;
  both SDKs already decode unknown types.

### Fixed

- An import or promote source file is admitted against its context's
  storage quota once, before its first write, and is not refused for
  the quota after that (#1212). Before, a source file whose passage took
  the context to its ceiling was refused at its associations, left
  half-applied under an open import marker, and the 507 claimed
  `integrity: "nothing_written"`. A storage-quota 507 (the one that
  carries `integrity`) now always means the refused source file wrote
  nothing; a 507 partial write, whose message names what landed, still
  comes from capacity trouble partway through. A context can overshoot
  its ceiling by one source file per import running into it at once. A
  refused source file that did write part of itself now leaves a
  `taguru::audit` line (`import source refused` /
  `promote source refused`).
- A re-import or promotion whose new passage fails to store no longer
  strands the source's reader annotations on no passage (#1221). A
  source file carrying a passage now leaves the old one in place for
  its own store to overwrite instead of removing it first, so a refused
  store (disk trouble, or the passage-log backstop) keeps the old
  passage with its annotations, and an export taken before the retry
  carries them. Before, the notes still listed but the export left them
  out. **Change feed**: re-importing a source with no associations now
  reports `source_stored` alone, without a `source_retracted` first.

## [0.12.1] - 2026-12-12

A patch release of dependency updates that the server binary runs with.
`tree-sitter` 0.27 carries upstream parser fixes for malformed input, and
`ureq` 3.6 keeps connection deadlines on proxied connections. The
server's on-disk formats, HTTP response shapes and `PROMPT_VERSION` are
unchanged, and the SDKs change only in version.

### Changed

- Dependencies: `tree-sitter` 0.27.2 (#1204), used by `taguru-code` to
  parse Rust sources. Its 0.27.1 fixes a case where error recovery on
  malformed input could keep re-entering recovery without advancing,
  and 0.27.2 fixes further edge cases in the C library (reverse cursor
  traversal with large child indices, symbol names with embedded NUL).
- Dependencies: `ureq` 3.6.0 (#1201), the client for the embedding
  provider. Connection deadlines now hold during proxy `CONNECT` and TCP
  fallback. It also moves `rustls` to 0.23.49.
- Dependencies: `fastembed` 7.8.1 (#1202), which validates the size of
  each embedding batch it returns. Since 7.8 its tokenizer regex backend
  is a feature, so `local-embed` now enables `onig` explicitly and the
  minimum `fastembed` is 7.8.1. Patch updates: `getrandom` 0.4.4. The
  `jsonschema` 0.65.0 update and the SDK updates are confined to dev
  dependencies.

## [0.12.0] - 2026-12-11

A minor release about tables, Office files and OCR. The LangChain SDKs
read Excel workbooks (#1115, ADR 0061), flow diagrams drawn with shapes
(#1118, ADR 0064), PPTX charts (#1117, ADR 0059) and, through a Tesseract
OCR adapter, scanned PDF pages and image files (#1116, ADR 0062). A
Markdown table becomes its own paragraph with a `table` locator, and
passage-search hits now say which section and locator a paragraph has
(#1114, ADR 0060). This is an additive response change; the server's
on-disk formats are unchanged. Two changes are **Breaking
(re-extraction)**: a table cut into chunk pieces repeats its header on
every piece, and a segment that holds a table is prompted to extract
each cell as one fact (#1147, ADR 0063; #1190, ADR 0066).
`PROMPT_VERSION` moves from 8 to 9 for the first and from 9 to 11 for the
second, so `taguru extract` re-extracts every segment on its next run.
Connector parser versions move up, so a connector checkpoint from 0.11.x
re-reads PPTX, DOCX, HTML, PDF and Markdown or text files. An
object-storage sync skips an object whose listing fingerprint still
matches its checkpoint, so that object keeps its earlier extraction until
it changes. See **Fixed** for parity fixes between the two
SDKs and a group-restore fix in `taguru import` / `POST /import` (#1170).

### Added

- **Excel workbooks become table paragraphs** (#1115, ADR 0061). A new
  `XlsxConnector` (Python and TypeScript) reads `.xlsx` and `.xlsm`
  directly from their OOXML, with no new dependency, so the two produce
  the same text. Each worksheet is cut into blocks at blank rows. Each
  block becomes one table paragraph (`| a | b |` rows) under the sheet's
  name as its section and a `sheet` locator naming its range
  (`売上!A1:F30`). Values are copied as the file stores them, except that a
  number with a date or time format is written in ISO form: a date
  (`2025-01-01`), a time (`12:00:00`) or both (`2025-01-01 12:00:00`),
  as its format shows. No other number format (percents, currencies,
  thousands separators) is applied. Inside a cell, a line break becomes a
  space and `|` becomes `\|`. Hidden sheets, rows and columns, and formulas
  with no cached result are named in `partial_extraction`. Each chart, on
  a worksheet or a chartsheet, becomes one paragraph in the format PPTX
  charts use (ADR 0059), after its sheet's blocks, with a `sheet` locator
  naming the cells it is drawn over (`売上!C1:I16`). A chart or drawing
  that cannot be read, a chart that holds no data, is cut at
  `max_chart_rows`, or is of the newer chartEx kinds is named, and the
  rest of the workbook still reads. Charts are left out, largest first,
  rather than pushing a workbook over the passage cap. `extract_charts=False`
  (`extractCharts: false`) turns chart reading off. The default connectors of the
  local-file driver and of the object-storage sync include it, and that
  sync's content-type fallback knows the workbook types. `.xls` and `.csv`
  are not read.
- **Flow diagrams become step rows** (#1118, ADR 0064). `XlsxConnector`
  and `PptxConnector` (Python and TypeScript) read the arrows of a flow
  diagram drawn with shapes. A connector glued to a shape at both ends,
  with an arrowhead, becomes a row of one `| Step | Next step |` table
  paragraph per drawing (Excel) or slide (PowerPoint). Each end is named
  by the glued shape's text, or, for a textless frame or icon, by the one
  text shape in the group around it. The paragraph follows the drawing's
  shapes and charts, with the sheet's `sheet` locator, or the slide's body
  before its speaker notes. No position is used: lines only drawn near
  shapes, lines with no arrowhead, and ends that name no single step are
  counted in `partial_extraction` (`業務: 12 of 30 line(s) not read as flow
  steps`), except in a drawing or slide where no connector is glued at all
  (dividers, borders). Branch labels and swimlanes are not tied to steps. Like a
  chart, a flow paragraph is left out first when the text is over the
  passage cap. `extract_flows=False` (`extractFlows: false`) turns it
  off. In two public business-flow workbooks, 7% and 13% of the lines
  were glued and named this way.
- **Text in Excel shapes is read** (#1118, ADR 0064). `XlsxConnector`
  (Python and TypeScript) now reads the text of a worksheet's shapes (text
  boxes, flowchart boxes and the like, inside groups too), which it used to
  drop without naming. Each shape's text becomes one paragraph, a line per
  paragraph inside the shape, after the sheet's cell blocks, in the drawing's order together
  with its charts, with a `sheet` locator naming the cells the shape is
  drawn over. Shape text counts toward the passage cap as cell text does.
  This reads with `extract_charts=False` too, and a drawing that cannot be
  read is now named in that case as well. A hidden shape is not read and
  is counted in `partial_extraction`, as hidden rows and columns are. Of
  alternative content (`mc:AlternateContent`), only the first choice is
  read, or the fallback when there is none; this applies to charts too,
  which used to be read once per choice. Text in legacy VML drawings
  (comments, form controls) is still not read.
- **Passage-search hits say where the paragraph sits** (#1114, ADR 0060
  §2.8). A `sources/search` hit (single-context and cross-context, and a
  passage item in an evidence package) now carries the paragraph's
  `section` and `locator`, resolved exactly as `attributions[]` and a
  citation resolve them — a `table` locator means the hit is a table's
  rows. Each is left out when the paragraph has none, so this is an
  additive response change (`http_contract` unchanged). The Python and
  TypeScript SDKs' `PassageHit` gain both fields, and `TaguruRetriever`
  puts them in every document's `metadata["section"]` and
  `metadata["locator"]` (`{"kind", "value"}` or `None`), where the text
  lane's documents used to carry `section: None` and no locator.
- **PPTX charts become text** (#1117, ADR 0059). `PptxConnector` (Python
  and TypeScript) now reads each chart's own part and turns it into one
  paragraph on the slide's `slide` locator: the chart title, the axis
  titles, then table rows (`| | 売上 | 利益 |`) of series names, categories
  and values. Values
  are copied verbatim from the chart's cache, which in a PPTX is the only
  place the numbers live (the source workbook is embedded). A chart that
  cannot be read, holds no data, or has more rows than `max_chart_rows`
  (default 1000; `maxChartRows` in TypeScript), is named in
  `partial_extraction` instead of failing the deck. When charts would push
  the deck's text past the passage cap, the largest are left out and named
  instead. `extract_charts=False`
  (`extractCharts: false`) keeps the old behavior. The connector's parser
  version moves up (see "Parser versions" below), so connector checkpoints
  re-read decks they read before. A deck whose only content is a chart is no longer
  `ocr_required`. The values are the chart's raw cached values: number
  formats are not applied, so a date category reads as its serial number
  and a `0%` value as `0.25`.
- **Image files can be read through an OCR adapter** (#1116, ADR 0062).
  A new `ImageConnector` (Python and TypeScript) reads `.png`, `.jpg` and
  `.jpeg` files by handing them to the `OcrAdapter` it is given. Text that
  clears `min_chars` (default 16) becomes paragraphs cited by an
  `{"kind": "ocr_image", "value": "1"}` locator. Without an adapter, or
  when nothing usable comes back, the file is `ocr_required`. It is not in
  the default connector list, so a synced bucket or watched directory
  still reports images as `unsupported_format` unless the caller adds
  `ImageConnector(ocr_adapter=...)`. The object-storage sync's
  content-type fallback knows `image/png` and `image/jpeg` for that case.
- **A Tesseract OCR adapter** (#1116, ADR 0062). `TesseractOcrAdapter`
  (Python and TypeScript) recognizes scanned PDF pages and PNG/JPEG images
  offline. It is used only when passed, as
  `PdfConnector(ocr_adapter=TesseractOcrAdapter())` or the same for
  `ImageConnector`; the default languages are `jpn+eng` and PDF pages render
  at 300 DPI. Python: the new `ocr` extra (`pytesseract`, `pypdfium2`,
  `Pillow`) plus the `tesseract` program and its language data from the
  operating system. TypeScript: the optional peers `tesseract.js` and
  `@tesseract.js-data/<lang>` (the language data is read from those
  packages, never downloaded; Japanese also needs
  `@tesseract.js-data/jpn_vert`, which its data loads with it), and
  `pdfjs-dist` with `@napi-rs/canvas` for PDFs. Each bound is checked
  before the work: an image's or rendered page's pixels (`max_pixels` /
  `maxPixels`, default 40 million), the pages one request renders
  (`max_pages` / `maxPages`, default 100) and the time per page
  (`page_timeout` / `pageTimeout`, default 60 seconds). A page past one is named in a
  diagnostic, which joins the `ocr_required` message when nothing is
  recovered. A missing package, program or language makes the connector
  report `ocr_required` naming it, not fail the read. A space between two
  CJK characters is removed, since tesseract.js puts one between nearly
  every Japanese word. Tables are not rebuilt. The two SDKs run different
  Tesseract builds, so they can read the same scan into slightly different
  text.

### Changed

- **Breaking (re-extraction) — each table cell is extracted as one fact,
  symbols kept** (#1147, ADR 0063; #1190, ADR 0066). For a segment that
  holds a table, the extraction prompt, in `taguru extract` and both
  LangChain SDKs, now asks for one association per table cell: the row's name as subject, the column's header as label,
  and the cell as the table writes it as object. A symbol (`○`, `×`, `✓`)
  stays the symbol or its legend's word, with weight 1.0, even when it
  means no. A one-row example shows the form. Before, models rewrote
  symbols as `yes`/`no`, which the occurrence check removes, or dropped
  the column a cell sits under. On a support matrix, most cells were lost.
  With `--vocabulary` labels from other documents, some models still put
  a vocabulary label on a symbol table and drop its column.
  A one-character label survives the mechanical check when it is one of
  the segment's own column headers (`幅`); any other one-character label
  is still removed.
  A segment counts as holding a table when it has a Markdown table (a
  header line followed by its delimiter line) or a line that starts and
  ends with `|`, as the SDK connectors write table rows. The prompt for any
  other segment leaves the rule out. Stated for every segment, the rule
  led a local model to answer `yes` objects for a prose section, and the
  occurrence check then removed every fact.
  `PROMPT_VERSION` 9 → 11. `taguru extract` re-extracts every
  already-extracted segment on its next run. An SDK connector sync does
  not: it skips an object whose connector checkpoint still matches its
  raw bytes, parser and parser options, so that object keeps its earlier
  extraction until it changes.

- **OCR text is cited as OCR text** (#1116, ADR 0062). A PDF page whose
  text came from the configured `ocr_adapter` now carries an
  `{"kind": "ocr_page", "value": "N"}` locator instead of `page`, so a
  citation shows the text is OCR output. This changes the locators of
  documents read with an adapter: a caller that collects `page` locators
  must also collect `ocr_page`. Pages read from the PDF's own text layer
  keep `page`. `PdfConnector`'s parser version moves to `1.1.0` in both
  SDKs, so a connector checkpoint re-reads every PDF.

- **Breaking (re-extraction) — a table cut into chunk pieces keeps its
  header** (#1114, ADR 0060). When a table paragraph is larger than one
  chunk, every piece of it now opens with the table's header (the header
  and delimiter lines of a Markdown table; the first line of a paragraph
  whose first line starts and ends with `|`, as connector-written tables
  do), in `taguru extract` (including the ladder's split rung) and both
  LangChain SDKs. Before, only the first piece carried the column names.
  A header taking half a piece's room or more is not repeated, and those
  pieces carry no header.
  `PROMPT_VERSION` 8 → 9. `taguru extract` re-extracts every
  already-extracted segment on its next run. An SDK connector sync skips
  an object whose connector checkpoint still matches its raw bytes,
  parser and parser options, so that object keeps its earlier
  extraction until it changes.
- **Table rows are closed by a pipe at both ends** (#1117, ADR 0059). The
  DOCX, PPTX and HTML connectors (Python and TypeScript) now write a
  table row as `| a | b |` instead of `a | b`. Before, a table whose first
  or last cell was empty lost that cell's separator when the paragraph's
  edges were trimmed: a header row ` | B1` became `| B1`, one column short
  of the rows under it. Charts use the same row format. The DOCX and HTML
  connectors' parser versions move up (PPTX's moves with the chart
  change), so connector checkpoints re-read files they read before. The
  pipes add a few bytes per row, so a table-heavy document just under the
  passage cap can now be `content_too_large`.
- **A Markdown table is its own paragraph, cited as a table** (#1114, ADR
  0060). `taguru extract` (for a `.md` segment) and `TextFileConnector`
  (Python and TypeScript, for a `.md` file) insert the blank line a pipe
  table is missing before or after it, so the table no longer shares a
  paragraph with the heading or sentence around it. The stored passage of a
  `.md` file is therefore no longer byte-for-byte the file. Each table
  paragraph carries a `table` locator whose value is its 1-based position
  among the file's tables: `taguru extract` writes it as a locator line
  (its first), the connector as a `LocatorEntry`. The paragraph split is
  unchanged, so passages already stored keep their paragraph numbers;
  ingesting the file again replaces the source as any edit does. A `.txt`
  file is read as before.
- **Parser versions.** With the changes in this release, the connectors
  record these parser versions: PPTX `1.12.0` in TypeScript and `1.5.0`
  in Python, DOCX `1.10.0` in TypeScript and `1.3.0` in Python, XLSX
  `1.4.0` in TypeScript and `1.3.0` in Python, HTML
  `1.2.0` in both, text `1.1.0` in both, PDF `1.2.0` in both. A connector
  checkpoint written by an earlier release re-reads every PPTX, DOCX,
  HTML, PDF and Markdown or text file.

### Fixed

- **A vocabulary label holding U+FEFF is offered in TypeScript too**
  (#1185). The extraction prompt leaves out a reuse-vocabulary label that
  holds a control character or whitespace other than a space. TypeScript
  judged whitespace with `\s`, which counts U+FEFF; Python and the
  paragraph split use Unicode White_Space, which does not. Both SDKs now
  use White_Space, so such a label is offered in both.
- **`PdfConnector` counts a page's characters alike in Python and
  TypeScript** (#1182). Whether a page needs OCR, and whether its recovered
  text is kept, was judged with each language's own whitespace: Python's
  `str.isspace` and JavaScript's `\s` disagree on U+001C–U+001F, U+0085
  and U+FEFF, so a page near `min_chars_per_page` holding one of them could
  be `ocr_required` in one SDK and read in the other. Both now count, as
  `ImageConnector` does, every character that is not Unicode White_Space:
  the whitespace the paragraph split treats as blank. `ImageConnector`'s
  own set had left out U+0085, so a text of only U+0085 cleared its
  threshold yet held no paragraph; `PdfConnector` would have kept such a
  page as read and dropped it without `ocr_required`. `PdfConnector`'s
  parser version moves to `1.2.0` and `ImageConnector`'s to `1.1.0` in
  both SDKs, so a checkpointed file is read again.
- **The Python Tesseract adapter reads only PNG and JPEG images** (#1181).
  Pillow opens an image by its bytes, whatever its declared type, so a
  request labelled `image/png` or `image/jpeg` whose bytes were GIF, BMP,
  TIFF or WebP was recognized, and so was another format behind a PNG or
  JPEG signature (Photo CD). Like the TypeScript adapter, it now reports
  such an image `corrupt` without decoding it. The built-in connectors
  never sent one; only a direct or third-party call could.
- **The TypeScript Tesseract adapter checks its language data first**
  (#1180). Like the Python adapter, `TesseractOcrAdapter` now rejects a
  missing or unreadable `@tesseract.js-data/<lang>` package before it reads
  the content. It used to check only when the first unit was ready, so it
  rendered a PDF page first, and an input whose every unit was skipped, or
  whose format it does not read, resolved without naming the missing
  language.
- **A malformed PPTX chart fails the deck in Python too** (#1178). A
  chart part that is not well-formed XML makes the deck `corrupt` (ADR
  0059 §2.7). Python held to that only for a chart under a content type
  python-pptx parses; under any other type (`application/xml`, say) it
  named the chart as unreadable and read the rest, where TypeScript
  refused the deck. Python now refuses it too. Python PPTX parser
  version 1.7.0.
- **Office connectors accept and refuse the same XML in Python and
  TypeScript** (#1171, ADR 0065). The two languages parse Office parts
  with different XML libraries, so the same file read in one and was
  `corrupt` in the other. TypeScript read raw control characters and
  invalid bytes; Python decoded a part declaring Shift_JIS or ISO-8859-1,
  read a document whose DTD defined an entity, and in XLSX skipped the DTD
  check for a UTF-16 part without a byte order mark. Every part of
  `DocxConnector`, `PptxConnector` and `XlsxConnector` now passes one
  check in both languages. A part is `corrupt` if any of these holds:
  - its bytes do not decode, or a second byte order mark follows the
    first;
  - it holds a character XML forbids;
  - it declares an encoding other than UTF-8 or UTF-16 (including
    `utf8`), or one its bytes are not in;
  - its prolog declares a DTD.

  A UTF-16 part without a byte order mark reads when it opens with its
  XML declaration. Parser versions: Python DOCX 1.4.0, PPTX 1.6.0, XLSX
  1.4.0; TypeScript DOCX 1.11.0, PPTX 1.13.0, XLSX 1.5.0.
- **A group restore that stops partway leaves a valid table** (#1170).
  `taguru import` and `POST /import` write group records one at a time,
  and the order only accounted for a parent that drops a child. When a
  parent added a child whose own replacement had not landed yet, a
  persistence failure or the `POST /import` request budget running out
  between the two writes could leave a chain of groups deeper than the
  cap of 3. Until a retry succeeded or the server restarted, every group
  create and update was then refused, including on unrelated groups. The
  restore now removes child groups first and adds them after, so any
  stopping point leaves a table within the cap. A record that both drops
  and adds child groups may now be left with only the dropped ones taken
  out; the refusal counts these separately ("N more had only the child
  groups the restore removes taken out"), and `integrity` reports
  `durable_prefix` for them. Re-importing the stream still converges.
- **Python Office connectors refuse members they cannot measure**
  (#1169). The decompressed-size cap of `DocxConnector`, `PptxConnector`
  and `XlsxConnector` in Python took a bzip2 or LZMA member's size from
  its header, which a file can forge: a 2 KiB workbook declaring 10 bytes
  inflated 600 MiB during parsing. A member that did not inflate ended
  the measurement unchecked, so any bomb after it, deflate included, got
  through the same way. A package with a member compressed by a method
  other than stored or deflate (directories aside), or with a deflate
  member that does not inflate, is now `corrupt` before it is parsed,
  whether or not a parser would read that member, as the TypeScript
  twins already treated it, so both languages refuse the same files.
- **Office parts nested 101 to 256 elements deep read in TypeScript**
  (#1164). `DocxConnector`, `PptxConnector` and `XlsxConnector` in
  TypeScript refused any XML part nested deeper than 100 elements (the
  default of `fast-xml-parser`'s `maxNestedTags`): a deck or document was
  `corrupt`, a workbook drawing named as unreadable, where the Python
  twins read it. Every part now reads up to 256 elements deep in both
  languages, the limit python-docx and python-pptx already parse under;
  a deeper part fails the same way in both (Python's XLSX connector, which
  read any depth, refuses one too). The `fast-xml-parser` peer range
  becomes `>=4.5.5 <5.0.0 || >=5.3.8 <6.0.0`, the releases that honor the
  limit.
- **A connector paragraph no longer splits on a line of U+0085** (PR #1163).
  The HTML, DOCX, PPTX and XLSX connectors drop blank lines inside a
  paragraph and trim its edges, so that the paragraph splitter downstream
  sees one paragraph. They judged "blank" by the language's own `\s`,
  which differs from the splitter's Unicode White_Space: in TypeScript, a
  line of U+0085 stayed in and then split the paragraph in two, moving
  every later locator and section by one; in Python, a line of only an
  information separator (U+001C–U+001F) was dropped although the splitter
  keeps it. Both languages now use the splitter's rule, and write the same
  text. The four connectors' parser versions move up.
- **Excel cells with long runs of backslashes are read in linear time**
  (PR #1165). Escaping a cell's `|` retried a run of backslashes from each
  of its backslashes, so a cell of 16,000 backslashes took most of a
  second and the time grew with the square of the run. Each run is now
  read once, in Python and TypeScript; the text written is unchanged.
- **TypeScript DOCX, PPTX and XLSX read character references** (#1152).
  `DocxConnector`, `PptxConnector` and `XlsxConnector` in TypeScript left
  `&#26376;` and `&#x6708;` as written, where the Python twins read `月`.
  openpyxl writes every non-ASCII shared string this way, so a Japanese
  workbook it saved read as reference text. Numeric references are now
  decoded, once (`&amp;#26376;` stays `&#26376;`), and a part holding a
  reference XML forbids (an undefined entity such as `&nbsp;`, or a
  reference to an invalid character such as `&#0;`) is `corrupt`, as in
  Python. In DOCX and PPTX text and chart values, text split by a CDATA
  section is joined as Python joins it, where TypeScript kept only its
  first piece, and a chart value split by a processing instruction reads
  whole, as Python's ElementTree reads it. The TypeScript
  connectors' parser versions move (DOCX 1.8.0, PPTX 1.9.0, XLSX 1.1.0),
  so a checkpointed file is read again.
- **One object's connector failure no longer stops the object-storage
  sync** (#1151). In TypeScript, `PdfConnector`, `DocxConnector`,
  `PptxConnector` and `XlsxConnector` load their optional packages when
  they read, so a bucket holding a `.pdf` without `pdfjs-dist` installed
  ended `syncObjectStorage` (and the directory watch built on it) at that
  object, and the objects after it were never read. Now an object whose
  connector throws, in either SDK, fails alone: it is reported `failed`
  with an `unreadable` diagnostic carrying the connector's message (which
  names the missing package), is not remembered as read, so it is read
  again on the next pass, and the sync moves on. The local-file driver
  already handled a connector that throws this way.
- **A chart's row cap no longer builds the rows it cuts** (#1115). The
  shared chart reader behind `PptxConnector` and `XlsxConnector` (Python
  and TypeScript) built every data row of a chart, each as wide as its
  series count, before `max_chart_rows` cut them. A chart that states many
  points across many series could hold millions of cells however low the
  cap. It now builds only the rows it keeps and counts the rest; the text
  and the truncation message are unchanged.
- **The TypeScript SDK splits paragraphs at the same blank lines as the
  server.** `splitParagraphs` judged a line blank with `trim()`, which
  treats U+FEFF as whitespace and U+0085 as content — the reverse of
  `src/paragraph.rs`. A line holding only one of them moved a paragraph
  boundary, so the paragraph numbers the SDK computed (questions,
  sections, locators, fact citations) could point one paragraph away from
  where the server stored them. It now uses Unicode's White_Space, as
  Rust and the Python SDK do.
- **The TypeScript DOCX and PPTX connectors keep numeric-looking text as
  written.** The XML parser turned text such as `007` into `7` and
  `1.0E+3` into `1000`, so these connectors' text differed from the
  Python ones' for the same file. Both now keep the string. Connector
  checkpoints re-read these files through the parser versions above.
- **The TypeScript DOCX and PPTX connectors match XML by namespace, not
  by prefix** (#1119). They looked elements up by the prefix PowerPoint
  and Word write (`p:sp`, `a:t`, `w:p`, `r:id`), so a file another tool
  wrote with a default namespace or other prefixes read as empty or
  `corrupt`, while the Python connectors read it. Both now read such a
  file as Python does. A part that uses a prefix it never declares is
  `corrupt`, as in Python, and so is a DOCX with no WordprocessingML body
  (such as an ISO Strict file, whose text TypeScript used to read)
  or a package whose relationships part is in another namespace.
- **Footnotes, comments, SmartArt and the like are named under any
  prefix** (#1122). The DOCX and PPTX connectors (Python and TypeScript)
  found the content they do not read (footnotes, endnotes, comments, text
  boxes, SmartArt, embedded objects, charts the shape walk never reaches)
  by searching the XML for the usual prefixes, so a file written with
  other prefixes lost its `partial_extraction` diagnostic. They now look
  these elements up by namespace in the parts they already parsed. A PPTX
  is now checked only in the slides the presentation lists, not in every
  `ppt/slides/slideN.xml` part in the package.
- **The TypeScript DOCX connector finds a document's parts through its
  relationships** (#1125). It read the body from `word/document.xml`, the
  styles from `word/styles.xml` and the title from `docProps/core.xml`,
  the paths Word uses, so a DOCX another tool wrote with other part names
  was `corrupt` (or lost its headings or title), while the Python
  connector read it. It now follows the package's relationships, as
  python-docx does. A package with no document relationship is `corrupt`
  in both, even when `word/document.xml` is there.
- **The TypeScript DOCX and PPTX connectors check the main part's
  content type** (#1129). They read whatever part the package's document
  relationship pointed at, so a file whose `[Content_Types].xml` declared
  that part as something else (a presentation inside a `.docx`, a Word
  template, a PowerPoint slide show) was read in TypeScript while Python
  reported it `corrupt`. Both now accept as the document or presentation
  part only what python-docx and python-pptx open: a Word document; a
  presentation or a macro-enabled one. Any other type for that part, no
  content type for it, or a `[Content_Types].xml` entry missing a
  required attribute, is `corrupt`.
- **The TypeScript DOCX and PPTX connectors check the other parts'
  content types too** (#1140). python-docx and python-pptx load a part
  whose content type is not its own as a plain part, so the Python
  connectors read no styles, slide, notes or core properties from it. The
  TypeScript connectors read those parts whatever their type. They now
  do as Python does: a mislabeled slide makes the PPTX `corrupt`; a
  mislabeled notes part gives no notes; a mislabeled core-properties part
  gives no core title, so the first heading or slide title is used; and a
  mislabeled DOCX styles part gives no style names, so only a paragraph's
  own outline level makes it a heading. One of these parts with no content
  type at all is `corrupt`, as in Python, and so is a mislabeled one that
  is not well-formed XML when its type is one that python-docx or
  python-pptx parses as XML.
- **The TypeScript DOCX and PPTX connectors check the whole package as
  Python does on opening it** (#1141). python-docx and python-pptx load
  every part they can reach through relationships when they open a file,
  so a fault in a part the connectors never read (a slide layout, a
  header) made the file `corrupt` in Python while TypeScript read it. The
  TypeScript connectors now follow the same relationships and refuse the
  same files: a part with no content type, a part that is not
  well-formed XML under a type the library parses as XML, a `.rels` part
  that is not well-formed, and (DOCX only, as python-docx does) a
  relationship to a part the package does not hold. python-pptx passes
  such a relationship over, and so does the TypeScript PPTX connector.
- **The TypeScript PPTX connector finds the presentation through the
  package's relationships** (#1128). It read `ppt/presentation.xml` and
  `docProps/core.xml`, the paths PowerPoint uses, so a PPTX another tool
  wrote with other part names was `corrupt` (or lost its title), while
  the Python connector read it. It now follows the package's
  relationships, as python-pptx does. A package with no presentation
  relationship is `corrupt` in both, even when `ppt/presentation.xml` is
  there.
- **A PPTX chart the shape walk never reaches is named even next to a
  chart frame with no chart in it** (#1124). The PPTX connectors (Python
  and TypeScript) counted each chart frame the walk reached as one chart
  and compared that with the `c:chart` references in the slides. A frame
  that declares a chart but holds no `c:chart` raised the first count
  alone, so a chart inside `mc:AlternateContent` on the same slide went
  unnamed. A walked frame now counts only the `c:chart` reference it
  reads.

## [0.11.2] - 2026-11-29

A patch release. The LangChain ingesters (Python and TypeScript) now
apply `taguru extract`'s mechanical removal rules instead of failing the
segment (#1098, #1101). The exceptions are the CLI's #758 prune and its
`--vocabulary` allowlist, which have no SDK counterpart. The ingesters
report each removal in the new `IngestOutcome.removed_items` and in the
`chunk_completed` event. SDK checkpoints now record removals and the rule
set they were accepted under. Checkpoints from earlier builds still load,
but are re-extracted instead of reused. The router's
route map can pin a context's id to its shard (#1108, ADR 0058). Existing
maps keep working, unless a line is keyed by a display name shaped like a
UUID (see **Changed**). `taguru extract`'s cross-chunk corrective turn now
names the item the model actually wrote (see **Fixed**). The server's
on-disk formats and HTTP response shapes are unchanged.

### Changed

- **The router's route map can pin a context's id to its shard** (#1108,
  ADR 0058). A `TAGURU_ROUTE_MAP` line whose key is a context id
  (`0190c0de-… = http://shard-b:8248`) says which shard holds that
  context. The router sends requests there without probing the other
  shards, and an import of the id lands there ahead of the line its
  `create` name routes to. Moving a context is now re-pointing one id
  line, not editing a name line that moves every context created under
  that name. The line is a hint: if its shard answers 404, the router
  forgets it and probes on the next request. Imports and group writes
  for an id that one shard holds while its line names another are
  refused with `409 conflict` and nothing applied, so a half-done move
  is not written past. Of a context listed by two shards, `GET
  /contexts` keeps the copy on the id line's shard. Name lines and `*`
  are unchanged, so existing maps keep working, with two exceptions
  for a display name shaped like a UUID. A line keyed by a
  non-canonical spelling (uppercase, unhyphenated, braced,
  `urn:uuid:`) is now refused at boot and reload, with the canonical
  id spelled out. A line keyed by a canonical UUID is not refused: it
  is now read as an id line, so creates under that name fall to `*`
  (or are refused as unrouted without one). The boot and reload log
  lines count `ids` and `names` in place of `contexts`.
- **The LangChain ingesters (Python and TypeScript) remove unsalvageable
  items instead of failing the segment** (#1098). Three kinds of item are
  now removed before any corrective turn, as `taguru extract` has removed
  them since ADR 0013: an array element that is not an object, an
  association or alias with a required field missing, null or empty, and
  an alias whose spelling equals its canonical. Before, these were sent
  back for correction, and a model that repeated them failed the whole
  segment. A local model returning a self-alias failed the first section
  of the `local_rag` example this way. Each removal is listed in the new
  `IngestOutcome.removed_items` and in the `chunk_completed` event's
  `removed_items`, worded as `taguru extract` reports it. Checkpoints
  record removals too; checkpoints written before this change still load.
  `lossy` mode is unchanged. Three more of the CLI's rules followed
  (#1101): an association whose label is a single character, a redaction
  placeholder used as a subject, object or alias spelling, and a label,
  name or alias spelling written with an ideograph outside JIS X 0208 that
  the chunk's text never uses (ADR 0039). The SDKs carry the same JIS
  X 0208 table as the CLI, generated by `scripts/gen_jis_x0208.py`. A
  reused checkpoint chunk skips these checks, so SDK checkpoints now
  record the rule set they were accepted under. A checkpoint from an
  earlier rule set, including every checkpoint written before this change,
  is re-extracted instead of reused. The occurrence check followed too
  (ADR 0013 §4, ADR 0036): an association whose subject or object the
  chunk's text never states is removed. A fake chat model in your own
  tests now has to answer with names its test document contains, or
  those associations are removed. Both SDKs read Rust's
  `char::is_alphabetic`, `char::is_alphanumeric` and `char::to_lowercase`
  from tables generated from the toolchain, because the runtime's own
  versions follow Python's or Node's Unicode version. A Rust test
  regenerates the tables and checks them. The per-segment alias rules
  followed last, so the SDKs now remove what `taguru extract` removes. An
  alias whose canonical names nothing any chunk's associations contain is
  removed instead of being sent back for correction (ADR 0013). An alias
  that still shadows an association name or still conflicts after its one
  cross-chunk corrective turn is removed, and the segment imports, instead
  of the segment failing (ADR 0022). Any other issue still standing after
  that turn fails the segment as before. The CLI's #758 prune (an alias
  rewiring a name an earlier segment settled on) and its `--vocabulary`
  allowlist have no SDK counterpart.

### Fixed

- **A cross-chunk corrective turn names the item the model actually
  wrote** (`taguru extract` and both LangChain ingesters). The cross-chunk
  checks index each chunk's answer after the per-chunk removals. The
  corrective turn replays the answer as the model wrote it, with the
  removed items still in place. When a self-alias at `aliases[0]` had
  been removed, the ask for a shadowing alias at `aliases[1]` named
  `aliases[0]`, which in the replayed answer is the self-alias. The ask
  now names `aliases[1]`. In `taguru extract`, the same fix applies to
  three other places, which now name the item's position in the answer
  as the per-chunk removals already do:
  - the removal records of the dangling-canonical, claimed-alias (#758)
    and uncorrected-alias (ADR 0022) prunes, on stderr, in the
    diagnostics sidecar and in the attempts trace
  - the issues quoted when a segment fails after its correction

## [0.11.1] - 2026-11-28

A patch release. `TAGURU_EMBED_AUTO` embeds on the flusher tick again
after silently doing nothing since 0.10.0 (#1096). Existing data needs
one explicit refresh per context (see **Fixed**). The `url` crate moves
to 2.5.9 for RUSTSEC-2026-0592. No on-disk format, response shape or
SDK surface changes.

### Security

- Dependency advisory: `url` 2.5.9 (`form_urlencoded` 1.2.3) for
  RUSTSEC-2026-0592, a stack overflow in `Url::origin()` on nested
  `blob:` URLs (#1084).

### Changed

- Dependencies: `parking_lot` 0.13 (#1088). Patch updates: `fastembed`
  7.7.1, `ureq` 3.5.2, `uuid` 1.29.3, `sha2` 0.11.1,
  `unicode-normalization` 0.1.26, `regex` 1.13.2, `libc` 0.2.191,
  `opentelemetry-otlp` / `opentelemetry_sdk` 0.33.1. The SDK changes
  are confined to dev dependencies.

### Fixed

- **`TAGURU_EMBED_AUTO` embeds again** (#1096). Since 0.10.0 the
  flusher tick handed each flushed context's display name to the
  refresh, which looks contexts up by id. Any context whose name differs
  from its id was skipped silently, which is every context created
  since #964. Neither glosses nor paragraphs were ever auto-embedded,
  and passage search ran without its vector lane. Existing data is not
  backfilled on upgrade: run `POST /contexts/{id}/embeddings/refresh`
  once per context that was never refreshed by hand. New writes are
  embedded on the flusher tick again.

## [0.11.0] - 2026-11-19

A vocabulary and hardening release. Extraction's terms get one meaning
each — segment, chunk, piece, paragraph (#1057, #1059, #851, #1069) —
which renames on-disk checkpoint keys, CLI output and SDK fields
(see **Changed**, the entries marked Breaking). Three review sweeps
(#1072, #1073, #1074) fix proxy path traversal, redaction leaks,
deletion resurrection, WAL and compaction durability, grant leaks,
`/health` latching, metric label collisions and SDK contract drift.
Re-extraction: `--redact` documents re-extract once (`redact4`), and
code maps rebuild on the next `taguru-code sync` (`FACTS_VERSION` 2).

### Added

- **One place that defines extraction's levels** (#1060, #851).
  `docs/extract.html` opens with a Terms section: document, segment,
  chunk, piece and paragraph, what each is, who decides it, where it
  shows up, and how they nest — including that a piece is the text one
  model call sees (an unsplit chunk is one piece with the chunk's id),
  and that a failure stays inside its segment. `docs/modeling.html`'s
  granularity table links to it.

### Fixed

- **A router refuses an unroutable import `create` with
  `400 invalid_argument`** (response shape: status and code). It
  answered `404 no_context`, while `POST /contexts` refuses the same
  name with `400 invalid_argument`; both now say no shard owns the name.
- **SDK `flush()` raises on a partial router flush.** A router's
  `POST /flush` lists unreached shards in `unreached`, and `flush()`
  returned only the flushed names, so a partial flush looked complete.
  It now raises `ShardUnreachableError` carrying the unreached list;
  the return type is unchanged.
- **`/health` recovers once a failing context heals or is deleted.**
  The flush-failure set was keyed by whatever name the caller passed:
  the periodic flush used the display name, the post-write recovery
  flush the id, and delete/rename never cleared it — a failure recorded
  by id kept `/health` at 503 until restart, deleting the failing
  context did not clear it, and a same-named context's success hid
  another's real failure. It is keyed by context id and cleared on
  delete.
- **Per-context metrics carry a `context_id` label** (response shape:
  additive label). `taguru_context_*`, `taguru_replication_lag_*`, and
  `taguru_replica_{applied_seq,shipped_seq,behind_seconds}` labelled by
  display name only, so same-named contexts emitted duplicate series and
  Prometheus dropped one — a stalled replica lane could hide behind a
  caught-up namesake. Queries selecting on `context` keep working; the
  series are new, so graphs do not join with pre-upgrade history.
- **`taguru inspect` flags a sidecar the server would reset.** It judged
  `.meta.json` as untyped JSON, so a type-mismatched or unreadable
  sidecar — which boot treats as degraded, resetting name, description,
  usage, and pin — reported ok.
- **Benchmark and evaluate.** Rerunning an interrupted benchmark cell
  read the previous attempt's `diagnostics.jsonl`, double-counting,
  dropping records, and turning written segments into failures; it is
  removed before the run. An expected source matches whole path
  components (`brewery.md` no longer matches `microbrewery.md`). A blank
  `expected_concepts` entry is refused at load (it matched every hit in
  benchmark and none in evaluate). `taguru estimate` prices passage
  vectors arithmetically instead of allocating them (hundreds of MB, or
  an abort, for large `--embedding-dims`). `evaluate --assembly`
  deduplicates hits on `(source, paragraph)` before the `limit` cap and
  refuses a `limit` above the evidence endpoint's 200 instead of being
  silently clamped; the embedded `budget.*` and `missed` definitions
  match what is computed.
- **SDKs (Python, TypeScript, LangChain).** `CompactOutcome` carries
  `image_persisted` and `passages_compacted` — a failed compaction no
  longer reads as a success. A router's `unreached` shards ride the
  directory and cross-search results, and the ingester refuses a
  partial directory view instead of reporting "no such context". A
  router's `502 shard_unreachable` raises `ShardUnreachableError`, not
  an embedding failure. Retrievers send groups as `group_ids` (a group
  past 1,000 members no longer silently empties the text lane) and raise
  when every lane of a multi-target search fails. `DirectoryEntry` has
  `schema_mode`. Retractions no longer retry on an ambiguous failure.
  Python: one cancelled caller no longer cancels the shared version
  probe for the rest. TypeScript: a response body that fails mid-read
  is a retryable `TransportError` (it escaped as a raw exception and
  disabled the version probe), an abandoned `exportStream` releases its
  connection, and `EHOSTUNREACH`/`ENETUNREACH`/`ETIMEDOUT` on `connect`
  count as pre-connect. Both LangChain packages now require taguru
  `>=0.11.0` (Python) / `^0.11.0` (npm): they use `ShardUnreachableError`,
  which 0.10.0 does not have — every package moves to 0.11.0 in lockstep.
- **The router refuses `..` segments delimited by `\`.** The proxy's
  dot-segment check split paths on `/` only, while the outbound URL
  parser reads `\` as `/`: `POST /contexts/<id>/..\..\import` reached a
  shard as `POST /import`, past the router's own per-batch routing.
- **`--redact` masks a private key that follows a credential
  assignment, and stops failing quoted credentials.** In
  `SECRET_KEY=-----BEGIN PRIVATE KEY-----…` the assignment's value
  (`-----BEGIN`) shadowed the whole key match, so the key body reached
  the model, passages, and `import --refuse-sensitive` unmasked. A
  secret is now shadowed only when the owning match holds it whole, and
  one that starts inside an earlier match and runs past it (a key block
  one byte into a credential's value) has its remainder masked too. The
  output scan read the JSON-encoded batch line, so the `\"` of a masked
  `DB_PASSWORD="…"` read as a new credential and failed the segment,
  discarding its checkpoint, on every run; it now scans the decoded
  string values.
- **A deletion that boot cannot finish stays deleted.** The boot sweep
  removed the `.deleted` marker even when an unlink failed, and the
  same boot registered the surviving `.ctx` — the deleted context came
  back. The marker now stays until the family is gone, and a lazy
  bucket boot no longer registers stems the sweep vetoed.
- **Export drops paragraph locators whose source stored no passage.**
  Import refuses a paragraph in a passage-less batch, so such a context
  exported a stream its own import refused. The pass honors the export
  deadline like the rest of the render.
- **Concurrent imports creating the same context id no longer fail at
  random.** A batch that lost the create race was refused with
  `no_context` while the winner was still writing; it now waits for the
  winner (and creates the context itself if the winner failed).
- **A failed WAL rewind no longer leaves the byte count ahead of the
  file.** A reset or truncate whose shrink landed but whose sync failed
  left `wal_bytes` at the old length; the next partial-apply rollback
  then cut inside a fresh record and the log was quarantined as corrupt.
- **Compaction publishes its image before releasing the context.**
  Writes admitted between the in-memory swap and the publish were
  validated against the compacted graph but, after a crash, replayed
  against the old image — to a different result or a refusal.
  `image_persisted: false` now means the rebuilt image was not durably
  published, in one of two shapes: it could not be written, and the
  context keeps its previous image (nothing retries it; compact again
  once the disk recovers), or it landed but its directory fsync failed
  even after one synchronous retry, and the context runs on the
  compacted image — matching the disk — refusing writes until the next
  flush re-publishes it durably (no write is validated against a graph
  a power loss could drop). It used to mean the compacted graph stood
  in memory until a later flush landed.
- **A file published before its fsync failed is treated as written.**
  `write_atomic` reported a post-rename directory-fsync failure like a
  failed write; a group create, update, rename, or restore then rolled
  memory back while the file stayed on disk and re-registered at the
  next boot. Memory now follows the published file, and a restore counts
  that record toward `durable_prefix`.
- **A context-scoped key's grant stays opaque.** A v0.9.7 import from a
  scoped key resolved names against every context before checking the
  grant, so the answer (403 with the real id, 404, or 409) told an
  out-of-grant context apart from an absent one; names now resolve
  within the grant only. A group write refused through an existing
  group's members no longer names the out-of-grant member ids.
- **Restore and write validation.** A group restore refused after some
  groups (or a schema record) landed reported `nothing_written`; it now
  reports `durable_prefix`, and an I/O failure is no longer marked
  `retryable_after_correction`. `POST /contexts/{id}/sources` refuses
  passages over import's 8 MiB passage cap and the ids export reserves
  (`export:empty`, `export:unsourced`); `explain` validates `source_id`
  like every other source endpoint.
- **Router: a single-shard router checks import `create` blocks against
  the route map** instead of creating contexts the map does not route.
- **Replica: a manifest re-PUT within the same second is applied.**
  Change detection compared second-granular Last-Modified only; it now
  includes ETag and version.
- **Explain no longer answers 500, or reports another generation's
  rank,** when the source is re-registered with more paragraphs during
  the call.
- **Keyring and route-map reloads never re-arm an older version.** A
  SIGHUP reload read the file before taking the reload lock, and the
  config watch (the router's map watch alike) read and applied outside
  any serialization — an older keyring could overwrite a newer one and
  re-enable revoked tokens, an older map could replace a newer one, and
  a file reverted after a SIGHUP read as unchanged to the watch. Every
  reload now reads, judges, and swaps under one lock, off the async
  workers, and SIGHUP and the watch share the digest of the last content
  judged. A SIGHUP that arrives mid-tick is no longer dropped. The
  failed-auth throttle's docs now say what it
  does: it slows wrong guesses and never blocks a correct token (so a
  shared IP cannot lock the real client out); token entropy is the
  brute-force defense.
- **Registry durability edges.** With `TAGURU_WAL=0`, sidecar-only
  writes (rename, meta update, schema install, config bump, usage)
  published a graph revision the on-disk image did not reflect. A
  repeated `retract_source` advanced the revision and emitted
  `SourceRetracted` (twice, when the passage went next). A create that
  failed after publishing files now removes them.
- **Extract.** A segment that redaction grew past the 8 MiB passage cap
  is refused before any model call, not after every one. A piece split
  for length or timeout records the split in the checkpoint, so a
  resume goes straight to its children (on-disk: an optional `splits`
  map; older checkpoints load). Encrypted PEM private keys, whose header
  is followed by a blank line, are now masked; the ruleset version is
  `redact4`, so documents extracted with `--redact` re-extract once.
- **Code map (`taguru-code`).** A synced file that turns into a
  symlink, non-UTF-8, or unreadable file retracts its facts — judged by
  what the map holds, so a sync interrupted before saving its state does
  not leave them behind; a full
  re-sync (missing anchor or state) retracts files deleted meanwhile;
  the state file is written atomically; one refused file no longer stops
  the sync. Same-named definitions in one file each keep their location:
  trait-impl methods are named `<X as Trait>::fn` and remaining
  duplicates `name#2`, … — `find fmt` and `find X::fmt` still match
  (FACTS_VERSION 2: existing maps rebuild on the next sync). The data
  directory's self-exclusion survives `..` and symlinks (including an
  existing directory reached past a missing one), and the watch
  polls git with `--no-optional-locks`.
- **CLI and config.** `taguru communities` chunks its passage lookups
  under the 1,000-item cap; a config line with a NUL is a usage error,
  not a panic; `taguru anchoring` keeps same-named sources apart;
  consolidation cuts an overlong headline to the 1,024-byte name cap;
  `TAGURU_EMBED_URL` without a model, an inapplicable `--take-over`, and
  an unparseable `RUST_LOG` now warn.
- **`TAGURU_EMBED_PARALLEL` is documented as the process-wide ceiling it
  is** (review on #1065). `--help` and `docs/getting-started.html` said
  it bounded one context's refresh and that concurrent refreshes across
  contexts multiplied it. Every refresh's provider call holds one of the
  same `TAGURU_EMBED_PARALLEL` permits, so contexts share the ceiling.
  Behavior is unchanged; only the description was wrong.
- **`taguru extract --help` and `taguru inspect` say "segment" where
  #904 left "document"** (#851). The help still described the input as
  documents and named a diagnostics `"document"` record the sidecar has
  written as `"segment"` since 0.10.0; `inspect` said `no document
  record` for an attempts log without its `segment` record. Wording only.

### Changed

- **Breaking (on-disk keys, SDK, CLI output) — a checkpoint holds
  pieces, and an OCR result holds texts** (#1069, #851). "unit" now
  means only a structural unit (a heading, an article, a speaker block)
  of chunk briefing. The extract checkpoint's `units` map is `pieces`,
  and its stderr lines say `N piece(s) re-extract`, `every piece of this
  segment re-extracts` and `N extracted piece(s) are checkpointed`. The
  LangChain SDKs' checkpoint stores follow: each Python JSONL line is
  keyed `piece` (was `unit`), the TypeScript file's map is `pieces`, and
  the pre-JSONL Python format is no longer read. No checkpoint written by
  a released version could resume under `PROMPT_VERSION` 8 anyway — the
  fingerprint holds it — so no run loses work it would otherwise keep;
  only a checkpoint written by an unreleased build since `PROMPT_VERSION`
  8 (still keyed `units`) is ignored, and its segment re-extracts.
  `OcrRecoveredUnit` is `OcrRecoveredText` and `OcrResult.units` is
  `OcrResult.texts` (Python and TypeScript). No aliases: Python's
  `OcrResult(units=…)` is a `TypeError`, and TypeScript's constructor
  throws on a `units` key rather than returning an empty result.
- **Wording — one meaning each for "section" and "unit"** (#1069,
  #851). `section` keeps its one meaning, the heading a source file's
  `{"paragraph", "section"}` line attaches to the paragraphs after it —
  no wire name changes; `docs/extract.html#terms` and the import
  reference define it. Consolidation's `--checks` and the MCP
  `audit_consolidation` description call the merge/contradiction/
  staleness results "checks" (was "sections"); the `audit_schema`
  description calls its result lists "lists" and now counts five of
  them (it said four). `import --url`'s refusal and lost-connection
  lines say `this request carried 1 record: …` (was `1 unit`). The
  long-running and connectors guides say "work item" (anchors
  `#work-items`, were `#units`), and the docs and SDK error text call
  the retract-then-apply boundary the source.

- **Breaking (CLI, configuration, on-disk keys, re-extraction) —
  "chunk context" is "chunk briefing"** (#851). `context` now names
  only the Taguru `context`. `--chunk-context` is `--chunk-briefing`,
  `TAGURU_EXTRACT_CHUNK_CONTEXT` is `TAGURU_EXTRACT_CHUNK_BRIEFING`, the
  trace's `chunk_context` record is `chunk_briefing`, and the
  `chunk_context` key in the extract manifest, checkpoint and attempts
  log `settings` record (and in a benchmark `manifest.json`) is
  `chunk_briefing`. The block the model reads opens `Chunk briefing (`
  instead of `Chunk context (`, so `PROMPT_VERSION` 7 → 8. No aliases:
  `--chunk-context` is an unknown flag, `extract` refuses to start while
  `TAGURU_EXTRACT_CHUNK_CONTEXT` is set (naming the new variable — it
  would otherwise run with the briefing silently off), and an `--out`
  written with the old keys re-extracts (it would anyway, under the new
  `PROMPT_VERSION`).
- **Breaking (configuration, SDK) — the corrective turn's replay cap
  says "replay"** (#851). `TAGURU_EXTRACT_CORRECTIVE_CONTEXT_BYTES` is
  `TAGURU_EXTRACT_CORRECTIVE_REPLAY_BYTES`, and the LangChain SDKs'
  `TaguruIngester` option `corrective_context_bytes` is
  `corrective_replay_bytes` (Python and TypeScript). No aliases:
  `extract` refuses to start while the old variable is set, naming the
  new one.

- **LangChain `TaguruRetriever(group_ids=…)` reads only the groups it
  searches** (#1024). It used to read the whole group directory
  (`GET /groups`) on every search to expand nested groups. The server
  computes a fingerprint for every row of that listing, so each search
  cost grew with every group and member in the deployment. It now
  walks down from the named groups with one `GET /groups/{id}` per
  group reached, in both the Python and TypeScript SDKs. The async
  Python and TypeScript retrievers fetch each nesting level
  concurrently, so a search costs at most 3 round trips. A deleted
  group (404) still contributes nothing. A group that fails to read
  keeps the members already reached beside any direct target, and with
  no direct target the failure still raises.

- **Breaking (CLI output) — `taguru import --url` counts requests, not
  chunks** (#1059, #851). "Chunk" now means only the slice of a segment
  `taguru extract` shows the model. The per-request progress line reads
  `request N/M: …` (was `chunk N/M: …`), and the summary ends `in N
  request(s)`. The refusal and lost-connection lines say `request N/M
  refused`, `connection lost after request N/M`, `this request
  carried …`, `… after this request were never sent` and `N request(s)
  already landed durably`; the oversized-source error names the
  `N-byte request budget`. A script matching the old wording on
  stdout/stderr must be updated. `--help` and `docs/import.html` follow,
  and `TAGURU_EMBED_PARALLEL` describes a "128-item batch dispatch".
- **Breaking (SDK) — `add_associations_batched` / `addAssociationsBatched`
  speak of batches** (#1059). The options `chunk_size` /
  `max_chunk_bytes` are now `batch_size` / `max_batch_bytes`, and
  `BatchApplyResult.chunks` is `BatchApplyResult.batches`, in both the
  Python and TypeScript SDKs. No aliases: the old names are gone.

- **Breaking (re-extraction) — the extraction prompt says "chunk" where
  it said "part"** (#1057, #851). The user turn's `part K of N`, the
  chunk-context block's preamble and the overview pass's prompts now
  read `chunk K of N` / "this chunk", in `taguru extract` and both
  LangChain SDKs. `PROMPT_VERSION` 6 → 7, so every already-extracted
  segment re-extracts on its next run. `taguru inspect` reads the
  chunk count from the new wording only: in an attempts log written
  before 7, a multi-chunk segment's rows show no `/N` total (a
  single-chunk segment's rows still read `chunk 1/1`). The docs follow:
  `docs/modeling.html`'s granularity table lists `chunk` alone, and its
  long-section example names the two sources `bert/2.2/segment-1` and
  `bert/2.2/segment-2`.

- **TypeScript SDK tests run on vitest 5** (#1018). Both SDK packages
  move their test runner from vitest 4.1.12 to 5.1.0. ADR 0049 listed
  vitest 5 as an upstream wait on `@stryker-mutator/vitest-runner`;
  that blocker left with Stryker (ADR 0051). Both suites pass the same
  tests as on vitest 4 (286 core, 1197 LangChain). Dev dependency only:
  the published packages are unchanged.

## [0.10.0] - 2026-11-17

An identifier release (#958). Contexts and groups get server-minted
UUID ids apart from their free-form, non-unique display names: every
path, member list, grant, quota, import header and file name takes the
id (ADR 0045, 0050–0053), and `taguru contexts` / `taguru groups` find
an id by name. A source keeps the string its caller chose, and every
field that names one says `source_id` / `source_ids` (ADR 0054); an API
key's name is its id, held to 1–64 characters of `A-Z a-z 0-9 . _ -`
(ADR 0055); a community's id is valid within one analysis and its hits
carry the `fingerprint` that survives re-runs (ADR 0056). File-format
records state `type` / `version` / `id` (format revision `2026-11-13`,
ADR 0042–0044). **Breaking**: `http_contract` 2 and `mcp_contract` 2 —
upgrade server and SDKs together; pre-rename request keys and the
retired `TAGURU_KEY_SCOPES` are refused by name, never silently
ignored. **On-disk format change**: a 0.9.7 data directory does not
boot — export it with 0.9.7 and import it into this build, which reads
the 0.9.7 export as migration input (ADR 0057; see *Upgrading from
0.9.7* below). Python 3.11+ is required, and Node.js 22.13+ on the 22
line or 24+ (not 23: `engines.node` is `^22.13.0 || >=24`); MSRV 1.96.

### Upgrading from 0.9.7

0.10.0 changes the data directory, the wire and the configuration
incompatibly. Upgrade in this order (the details are in the entries
below and in
[docs/import.html#upgrading-from-0-9-7](https://t0k0sh1.github.io/taguru/import.html#upgrading-from-0-9-7)):

1. **Data.** A 0.9.7 data directory does not boot on 0.10.0. Export it
   with 0.9.7 (`taguru export --out DIR`), then import the export into an
   empty data directory with 0.10.0 — `taguru import DIR` offline,
   *before* the server's first start (offline import takes the
   directory's lock), or start 0.10.0 on the empty directory and use
   `POST /import` on that single instance (not through
   `taguru router`, not with `taguru import --url`). Contexts and groups
   keep their names and get new ids. Derived communities and
   consolidation artifacts come over as plain contexts: re-run
   `taguru communities` / `taguru consolidation` once.
2. **Configuration.** Rename `TAGURU_KEY_SCOPES` to `TAGURU_KEY_GRANTS`
   (a deployment still setting the old name refuses to boot).
   Rewrite the `contexts` lists in `TAGURU_KEY_GRANTS` and the keys of
   `TAGURU_CONTEXT_QUOTAS` from names to the new ids
   (`taguru contexts --name NAME` prints them). Key names in
   `TAGURU_API_TOKENS` must be 1–64 characters of `A-Z a-z 0-9 . _ -`.
3. **Clients.** Upgrade the server and the SDKs together
   (`http_contract` 2, `mcp_contract` 2). Paths and request bodies take
   context and group ids, never names; fields that name a source say
   `source_id`.

### Added

- **A v0.9.7 export imports into this build** (ADR 0057; supersedes in
  part ADR 0045 §2.7 and ADR 0053 §3): the last release's export is
  accepted as migration input by `taguru import FILE|DIR...` offline and
  by `POST /import` on a single instance. Context and group names are
  matched against the receiving instance: a name exactly one context or
  group carries keeps its id, an absent one gets a newly minted id, and
  a name several share is refused (409) with nothing written. Child
  groups resolve within one run, so group file order does not matter,
  and re-importing changes nothing. A file cannot mix the two formats;
  `taguru import --url` and `taguru router` refuse v0.9.7 bodies, naming
  the two entrances that read them. Every pre-id refusal (boot,
  `taguru inspect`) points at the upgrade section of docs/import.html.
  Export always writes the current format, and its help now gives the
  real file names (`{name}.jsonl`, `{name}.{id}.jsonl` for twin names).

- **The LangChain ingesters' context-id lookup is public**:
  `TaguruIngester.contextId()` (TypeScript) and `context_id()` /
  `acontext_id()` (Python) return the id the ingester's context name
  resolves to, or `null`/`None` when no context carries the name.

- **`taguru contexts` — find a context's id by its name** (#967, ADR 0045
  §2.4): lists a running server's contexts as `ID<TAB>NAME` lines (or
  `--json`), and with `--name NAME` keeps only the rows whose name is
  exactly `NAME` — names are not unique, so several lines can come back
  and you pick by id; no match exits 1. The id it prints is what every
  other verb's `--context` takes. It is a client-side filter over the
  paged `GET /contexts`, so the wire is unchanged.

- **`taguru groups` — find a group's id by its name** (#997): the `group`
  twin of `taguru contexts`. Lists a running server's `groups` as
  `ID<TAB>NAME` lines (or `--json` `[{id, name, description}]`), and with
  `--name NAME` keeps only the exact matches — names are not unique, so
  several lines can come back; no match exits 1. The id it prints is
  what `/groups/{id}`, every `group_ids` list, and `taguru communities
  --group` take. A client-side filter over the paged `GET /groups`; the
  wire is unchanged.

### Changed

- **Breaking (configuration and wire) — pre-0.10.0 auth and request
  names refuse instead of being ignored.** A deployment still setting
  `TAGURU_KEY_SCOPES` refuses to boot, and a SIGHUP/`--config` reload
  carrying it is refused with the previous table kept, naming
  `TAGURU_KEY_GRANTS` — unread, it left every key with the default admin
  grant. A grant object with any key besides `role`/`contexts` (say
  `groups`, or a typo'd `context`) is refused the same way, because
  unread it granted every context. A context-scoped key (a grant listing
  `contexts`) can no longer create contexts: `POST /contexts` and MCP
  `create_context` answer 403 `forbidden`, since the minted id would lie
  outside its grant. The pre-rename request keys are refused with 400
  `invalid_argument` naming their replacement, over HTTP and MCP alike,
  instead of being dropped under a 200: `POST /groups` `contexts`/
  `groups`; `PATCH /groups/{id}` `add_contexts`/`remove_contexts`/
  `add_groups`/`remove_groups`/`contexts`/`groups`;
  `communities/search` `derived`; and the cross-context `/recall`,
  `/query` and `/sources/search` `contexts`/`groups` (which, sent beside
  a valid `group_ids`, used to narrow the search silently) — on a single
  instance and through `taguru router` alike.

- **Breaking — `mcp_contract` is 2.** `retrieve`'s `citations[].source`
  became `source_id`, and required tool arguments were renamed
  (`context` → `context_id`, `name` → `group_id`, `sources` →
  `source_ids`); `GET /version` and MCP `initialize` report it.

- **Breaking (wire) — a partial router fan-out names unreached contexts
  by id**: `unreached` entries are `{shard, context_ids, error}` (was
  `contexts`; they already held ids). Rides `http_contract` 2.

- **Breaking (wire) — community ids are valid within one analysis; hits
  carry the fingerprint that survives re-runs** (#1050, ADR 0056;
  `http_contract` 2). A community's id (`L0-3`) is positional, so a re-run
  of `taguru communities` can give the same id to a different cluster; the
  contract now says so, and `POST /contexts/{id}/communities/search` hits
  (and evidence items' embedded `community`) carry the community's
  `fingerprint` — equal exactly when its content is equal — to recognize
  it across re-runs. `taguru communities` now tags each summary with its
  fingerprint and the hit reads it from the same record as its text, so
  the fingerprint always describes the text served, even while a re-run is
  rewriting the artifact; the manifest's `level`/`parent_id`/
  `concept_count` join a hit only when the manifest describes that same
  fingerprint. `fingerprint` is absent when the summary carries none: an
  artifact built before this build reports it after its next `taguru
  communities` run, which reuses every unchanged summary and so makes no
  LLM calls. Columns that point at a community say `_id`: a hit's
  `community` is `community_id` and `parent` is `parent_id`, and
  `GET /contexts/{id}/communities` lines say `parent_id` and `child_ids`
  (a line's own `id` is unchanged). The MCP `search_communities` tool and
  the Python and TypeScript SDKs' `CommunityHit` follow. Unchanged: the
  artifact's stored `communities:manifest` record, and ADR 0006 §9's
  wording that a hit's community is prefixed `community:` is corrected —
  the bare id rides the wire, and the prefix is the artifact's source id.

- **Breaking (configuration) — an API key's name is its id, and is held to
  1–64 characters of `A-Z a-z 0-9 . _ -`** (#1049, ADR 0055). The name in
  `TAGURU_API_TOKENS=name:token` stays the operator's own string — nothing
  is minted — and keeps keying grants (`TAGURU_KEY_GRANTS`), the per-key
  rate limit, OAuth delegations (`key@client` in `oauth.json`), the access
  log and audit lines. What changes is the accepted set: a name outside it
  (a space, non-ASCII, a control character, more than 64 bytes; `@` was
  already refused, reserved for OAuth) now refuses boot, or keeps the
  previous table on a hot reload, and the refusal names the entry by its
  position, never its content. Renaming a key to fit means renaming its
  `TAGURU_KEY_GRANTS` entry in the same edit, and OAuth clients delegated
  under the old name consent again. No wire change; 403/429 texts keep
  naming the key, and `TAGURU_API_TOKEN`'s implicit `default` is unchanged.

- **Breaking (wire) — every field that names a source says `source_id` /
  `source_ids`** (#1038: #1039, #1040, #1041, #1042; ADR 0054;
  `http_contract` 2). A source's id is still the string its caller chose —
  a path, a URL, a title; nothing is minted — and it stays the key that
  makes re-ingesting idempotent (import replaces per source id). Only the
  field names change:
  - **Writes:** the `POST /contexts/{id}/associations` element's `source`
    is `source_id` (an element still carrying `source` is refused 400 on
    `associations[i].source`, so an old caller's facts never land unsourced
    silently); `POST /contexts/{id}/sources/retract` takes `{source_id}`;
    `POST /contexts/{id}/promote` takes `source_ids`; every import report
    row (`POST /import`, promote, promote dry run, `taguru import --json`'s
    `batches` and `failed_batches`) names `source_id`.
  - **Listing:** `GET /contexts/{id}/sources` answers `{total, entries:
    [{id, …}]}` — the duplicate bare `sources` list is gone and
    `entries[].name` is `id`.
  - **Reads:** every attribution (`recall`, `query`, `explore`, `activate`,
    `paths`, `unreachable_from`, and associations inside the evidence
    package) says `source_id`; `POST /contexts/{id}/citations` takes
    `{source_id, paragraph}` and answers `{text, source_id, section,
    locator}`; `POST /contexts/{id}/sources/lookup` takes `source_ids`;
    passage search hits (`/contexts/{id}/sources/search` and the
    cross-context `/sources/search`) say `source_id`; and
    `sources/search/explain` takes and answers `source_id`. A request that
    still sends only the old `source`/`sources` is refused 422
    `malformed_request`, naming the missing `source_id`/`source_ids`; an old
    key sent beside the new one is ignored, not refused.
  - **Evidence, audit and change feed:** the evidence package's
    `citation_refs[]`, `corroboration.attributions[]` and `citations[]` say
    `source_id`, and `corroboration.sources` is `corroboration.source_ids`;
    `POST /contexts/{id}/consolidation/audit`'s `objects[].sources` and
    staleness candidates' `sources` are `source_ids`, and a contested
    candidate's `supporting_sources`/`disputing_sources` are
    `supporting_source_ids`/`disputing_source_ids` — so are the judgment
    payloads `taguru consolidation` stores in its derived context from this
    build on; the change feed's `source_stored`/`source_retracted` events
    carry `source_id`.
  - **MCP:** `add_associations`, `retract_source`, `promote`,
    `cite_passage`, `lookup_passages` and `explain_search` take the same
    fields, and the composed `retrieve` tool's citations say `source_id`.
  - **SDKs:** Python and TypeScript follow — the association input's
    `source_id`, `retract_source(source_id)`, `promote(into, source_ids)`,
    `cite_passage(source_id, paragraph)`, `lookup_passages(source_ids)`,
    `explain_search(query, source_id)`, `ImportOutcome.source_id`,
    `SourceEntry.id`, `SourcePage` without `sources` (`iter_sources` still
    yields source ids), and the attribution, hit, citation, explanation,
    `CitationRef`, `CitationEntry`, `Corroboration` and `ChangeEvent`
    models' `source_id`/`source_ids`. LangChain Documents keep
    `metadata["source"]` (LangChain's loader convention), and so do
    LangChain's own ingest outcomes and events.
  - **Unchanged:** counts (`stats.sources`, the search plan's `filter`
    counts), the `/contexts/{id}/sources/…` routes (a collection name), the
    import stream's source header (`id`), the data directory's internal keys
    and file format, and the file formats on the shared format revision —
    eval-set files (`expected_sources[].source`,
    `expected_citations[].source`), `taguru evaluate` reports and benchmark
    run logs. A `taguru evaluate` report's evidence items embed the wire
    `citation_refs` verbatim, so those entries say `source_id`; the report's
    own locator fields keep `source`.

- **Breaking (MCP and LangChain) — the last `group` arguments take ids**
  (#997, closes #993). MCP's `get_group`, `update_group`, `delete_group`,
  `rename_group` and `export_group` take `group_id` (a `group` id — the
  id column of `list_groups`) where they took `name`; `create_group`
  keeps `name` for the display name. LangChain's
  `TaguruRetriever(groups=[...])` (Python and TypeScript) is
  `TaguruRetriever(group_ids=[...])`: `group` ids, never names — a name
  there resolves to nothing. `examples/langchain/local_rag` keeps the ids
  its `groups.create` / `groups.update` answer and hands those to the
  retriever.

- **Breaking (wire and file format) — every list that names a `group`
  takes ids** (#996, ADR 0050 / 0053; `http_contract` 2, file format
  `2026-11-13`). Nesting is `group_ids` on `POST /groups` and on the row,
  and `add_group_ids` / `remove_group_ids` on `PATCH /groups/{id}`; the
  cross-context searches (`POST /recall`, `/query`, `/sources/search`)
  take `group_ids`. A name where a `group` id belongs is a 400 (`is not a
  group id`), an unknown id is `no_group`, and the `conflict` refusal for
  a name several `groups` share is gone — two `groups` that share a name
  are simply two `groups`. A `group` import record is now `{type,
  version, id, name, description?, context_ids?, group_ids?}`: `id` is
  the `group`'s id and a restore lands under it wherever it is imported,
  the import report rows gain `id`, and the format revision moves to
  `2026-11-13`, so streams written by an earlier build are refused by
  `version`. `taguru export` writes each `group` as `{id}.group.jsonl`,
  so `groups` that share a name no longer fail the export. Behind
  `taguru router` an import broadcasts the records as they are: the
  empty `groups` the router used to create first, their removal after a
  refusal, and the refusal of a name split across shards are removed.
  A shard refusing after earlier shards restored the records answers
  `durable_prefix` and counts those restores, instead of passing the
  refusing shard's `nothing_written` through.
  `taguru communities --group` follows child ids. MCP's `create_group`,
  `update_group`, `recall`, `query` and `search_passages` take the same
  `group_ids` / `add_group_ids` / `remove_group_ids` fields. The Python
  and TypeScript SDKs follow: `GroupEntry.groups` is `group_ids`,
  `groups.create(group_ids=…)`, `groups.update(add_group_ids=…,
  remove_group_ids=…)`, `recall`/`query`/`search_passages(group_ids=…)`,
  and `GroupImportOutcome` gains `id`. `TaguruRetriever` follows child
  ids (and takes `group_ids` itself since #997, above).

- **Breaking (wire) — `groups` are addressed by id** (#995, ADR 0050 / 0052;
  `http_contract` 2). Every `/groups/{name}` route is now `/groups/{id}`
  (`GET`, `PATCH`, `DELETE`, `/export`, `/rename`), and a path that is
  not a canonical UUID answers 400 instead of a lookup. A `group` is
  created with `POST /groups {name, id?, description?, context_ids?,
  group_ids?}`, which answers the new row; `PUT /groups/{name}` is gone. The
  server mints the id unless the request brings one: a create under a
  standing id answers that row when the record is identical (a retry
  converges) and `already_exists` when it differs. Names are no longer
  unique — a create or rename under a taken name makes or keeps two
  `groups` apart by id. A row is `{id, name, description, context_ids,
  group_ids, fingerprint}`; `GET /groups` sorts by `(name, id)` and
  pages with `after` + `after_id`, as `GET /contexts` does. The lists
  in a body and the import records take ids as well (#996, above).
  Behind `taguru router` the router mints the id and every shard
  creates the `group` under it. A create that stops partway names the id and
  the shards that hold it, so it can be finished (`POST` again with the
  id) or, when the router minted the id, removed. MCP's group tools
  take the id in their `name` argument (except `create_group`, whose
  `name` is the display name) and `list_groups` takes `after_id`;
  `taguru communities --group` takes the id; `taguru export --url` walks
  the directory by `(name, id)`. The Python and TypeScript SDKs follow:
  `groups.get/exists/update/delete/rename/export` take the id,
  `groups.create` takes an optional id and returns the row, `GroupEntry`
  gains `name`, and
  `groups.list` takes `after_id`. `TaguruRetriever` resolves its `groups`
  through one read of the directory (by id since #997, above).

- **Breaking (on-disk format) — a `group`'s file is named by its own id**
  (#994, ADR 0050). Each `group` gets a minted UUID. Its file is
  `{id}.group` and records `{id, name, description, context_ids,
  group_ids}`, and child groups are referenced by id. Renaming a
  `group` now rewrites only its own record: no file moves, no parent is
  rewritten, and the `.grouprenaming` rename marker and its boot-time
  resume are removed. A data directory whose `.group` files predate ids
  refuses to boot, and the error names the migration (import a v0.9.7
  export into this build — see *Upgrading from 0.9.7*). `taguru inspect` reports such a
  file as a FAILURE. The wire follows in #995 and #996 (above).

- **Breaking (Python SDKs) — Python 3.10 is no longer supported**:
  `taguru` and `langchain-taguru` now require Python 3.11 or later.
  3.10 reached end of life in October 2026, and the fixed releases of
  `pillow` (13.0.0, pulled in by the `pptx` extra through `python-pptx`)
  and `filelock` (4.2.1) for this round of advisories require 3.11, so
  a 3.10 install could no longer resolve to an unaffected set. The SDK
  CI matrix's oldest entry moves from 3.10 to 3.11.
- **Breaking (TypeScript SDKs) — Node.js 20 is no longer supported**
  (#1013, ADR 0049): `taguru` and `langchain-taguru` now declare
  `engines.node` `^22.13.0 || >=24`. Node 20 reached end of life on
  2026-04-30, and pdfjs-dist 6.3+ (the PDF connector's parser) calls
  `Promise.withResolvers`, which Node 20 lacks. The SDK CI matrix is now
  22 and 24. Under ADR 0049's rule (a runtime is dropped three months
  before its upstream EOL), Node 22 itself is due to be dropped from
  releases cut on or after 2027-01-30.
- **MSRV is now 1.96** (#1013, ADR 0049): `rust-version` follows the
  release image's toolchain (`rust:1.96-alpine`), up from 1.89. A new
  CI job fails if the two differ and runs the full test suite at that
  version, which no job checked before.

- **Breaking (MCP + LangChain) — the single-context argument is
  `context_id`** (#967, final child of #961; rides the same unreleased
  `http_contract` 2): every MCP tool that addressed one context took
  `context`; it now takes `context_id` (a UUID — the `id` column of
  `list_contexts`, which is also how a name is looked up), mirroring the
  wire's `context_id` / `context_ids`. A call still passing `context` is
  refused with `missing required argument 'context_id'`; the search tools'
  "one of `context_id` / `context_ids` / `group_ids`" rule and its
  "not both" refusal follow the rename. `langchain-taguru`'s
  `TaguruRetriever` renames its `context` / `contexts` fields to
  `context_id` / `context_ids` (Python and TypeScript; a name was already
  refused since #965), and `TaguruIngester` keeps taking the context's
  display name — it resolves the id itself and refuses an ambiguous name.
  The CLI's `--context` usage text says `ID` throughout (`evaluate`,
  `calibrate`, `communities`, `consolidation`; `export` / `compact` take
  ids as well), the `extract` / `benchmark extract` refusal of a name
  points at `taguru contexts --name`, and the docs, READMEs, SDK
  quick-starts and examples show the create → `id` → find-by-name flow
  and the `context_id` argument. `TAGURU_KEY_GRANTS` keeps its `contexts`
  key (a grant lists the contexts a key reaches, values are ids); a
  Document's `context` metadata key in
  `langchain-taguru` is unchanged.

- **Breaking (configuration + wire) — grants and quotas are keyed by
  context id, and a derived context carries its parent's id** (#966,
  ADR 0045 §2.2, ADR 0048; same unreleased `http_contract` 2):
  `TAGURU_KEY_GRANTS`' `contexts` lists and `TAGURU_CONTEXT_QUOTAS`' keys
  are context ids (the `id` column of `GET /contexts`), never display
  names. An entry that is not a canonical id refuses boot — and a
  SIGHUP/`--config` reload carrying one is refused with the previous
  table kept — because a name would match no context ever, silently
  locking a key out or leaving a context uncapped. A rename therefore
  moves no grant and no quota, and `POST /contexts/{id}/rename` no
  longer needs the destination name in a scoped key's grant (a name is a
  label, not an address). Grant refusals echo the id as given and never
  the display name, so a scoped key can no longer learn that an
  out-of-grant id is live (or what it is called) from the message; the
  quota refusal names the context's id beside its name, the key the
  operator edits. Derived contexts: the default `taguru communities` /
  `taguru consolidation` artifact lives under an id derived from the
  source's id (still named `NAME::communities` / `NAME::consolidation`),
  so a rename or a twin display name never detaches it; the manifests
  record the source's id (`source_context_id` for communities,
  `context_id` for consolidation) instead of its name. An artifact
  built before this change is not found by default (the id it lives
  under is not the derived one, so a search answers the usual "run
  `taguru communities` to build it" and the next run builds a fresh
  one — the old context can be deleted; pointing `derived_id` at it
  fails its manifest's parse). `--into` takes an id on both commands
  (`taguru communities --json`'s report names `derived_id` +
  `derived_name`), and the wire field `derived` of `POST
  /contexts/{id}/communities/search` is `derived_id` (response:
  `derived_id` + `derived_name`; MCP `search_communities` follows); a
  scoped key needs the artifact's id in its grant too. A search whose
  override points at another source's artifact is a 409 naming the id the
  manifest recorded. The analysis stream header of `GET
  /contexts/{id}/communities` names the analyzed context as `context_id`
  (the column #965 left). The Python/TypeScript SDKs rename the
  `search_communities` option and `CommunityPage` fields to match.
  Nothing on the wire resolves a display name any more, so the
  ambiguous-name conflict (`AmbiguousName`) is gone with its last
  caller.
- **Breaking (file format + wire) — groups and cross-context search
  name their members by id** (#965, ADR 0045 §2.7/ADR 0046; same
  unreleased `http_contract` 2 and `"2026-10-01"` file format): a
  `group` record, `PUT`/`PATCH /groups/{name}` and every cross-search
  body now list `context` **ids**, never names — `contexts` became
  `context_ids` (`add_contexts`/`remove_contexts` became
  `add_context_ids`/`remove_context_ids`) on `POST /recall`, `/query`,
  `/sources/search` and the group routes, and a
  name in any of them is a 400 (`is not a context id`). A group listing
  and a `group` export line carry `context_ids`; the import outcome's
  `contexts` stays the member count. Cross-search responses tag every
  match/hit with `context_id` and the display `context_name` (the old
  `context` is gone), the plan's `contexts[]` entries carry the same
  pair, a graph-search plan's `contexts` is `context_ids`, and the
  cross cursor's `context` is `context_id`. Cross-`context` ties on an
  identical triple now break by context id (names repeat), so a cursor
  taken from the old order is not portable. Renaming a `context` no
  longer rewrites any `group` (members are ids), and a retrieval cache
  entry is keyed on the display name too, because responses echo it.
  A `group` file written before this change fails to parse (`contexts`
  is an unknown field) and is set aside as `.corrupt`; re-create the
  group or restore it from a fresh export. Through `taguru router`,
  the id is located by probing the shards (the route map stays
  name-keyed): an id no reachable shard carries is refused, and one an
  unreachable shard might own is sent there and answers a labeled
  partial. MCP tools follow the wire: `recall`/`query`/
  `search_passages` take `context_ids`, the group tools take
  `context_ids`/`add_context_ids`/`remove_context_ids`, and the cross
  cursor's `context` is `context_id` (the single-`context` `context`
  argument renames are #967). The Python/TypeScript SDKs rename the
  matching options and fields (`context_ids`, `add_context_ids`,
  `remove_context_ids`, `GroupEntry.context_ids`,
  `CrossMatchCursor.context_id`, `MatchPlan.context_ids`,
  `CrossAssociation`/`CrossPassageHit.context_id` + `context_name`,
  `SearchContextPlan.context_id` + `context_name`); the LangChain
  retrievers take `context`/`contexts` as ids and tag every Document's
  `context` metadata with the id.
- **Breaking (file format + wire) — import, export, promote and
  `extract` address a `context` by id** (#965, ADR 0045 §2.7; rides the
  same unreleased `http_contract` 2): a source header's `context` is
  now `context_id` (a lowercase hyphenated UUID — a non-UUID is
  refused by name, like a non-UUID path segment), and its `create`
  block gains a required `name`. `create` means "if no `context`
  carries this `context_id`, create it under this `name`", so a file
  that creates a `context` picks its id itself (a fresh UUID) and every
  later file repeats it; an existing id is used as is and `create` is
  ignored. A schema record's `context` is `context_id` too, and an
  export stream writes the id (with `create.name`) — a restore into
  another data directory reproduces the same id, a restore under a new
  id is an explicit rewrite. The import response's
  `batches[i].context` / `schemas[i].context` became `context_id`, and
  promote's `into` is the destination's id (a name is a 400). There is
  no compatibility with the old column: a file or response still
  carrying `context` fails with "unknown field `context`". The file
  format revision (`version`) moves to `"2026-10-01"` with it — every
  record family, since one date names the whole family — and a file
  stamped with any other date is refused by name.
  `taguru extract --context` and `taguru benchmark extract --context`
  take an id; the new `--name` (with `--description`) adds the create
  block. A router in front of shards sends a header whose id no shard
  carries to `create.name`'s shard, and to the first shard when there
  is no create block (which then refuses in the single-instance words).
  Grants and quotas are still keyed on display names (#966). The
  Python/TypeScript SDKs rename `ImportOutcome.context`
  and `SchemaImportOutcome.context` to `context_id`, and the LangChain
  ingesters write the new header (client-minting the id on a first
  ingest). Two output changes ride along: `taguru anchoring --json`'s
  `segments` entries carry `context_id` (the id) instead of `context`
  (the display name), and the import `taguru::audit` event keeps its
  `context` field name but now emits the context id, not the display
  name — so an audit-log consumer that aggregates by name must map ids
  through `GET /contexts`.
- **Breaking (wire) — `/contexts/{…}` paths take the context ID, and
  the directory row carries `id` and `name` as separate columns**
  (#964, ADR 0045; rides the same unreleased `http_contract` 2 as
  #937): every `/contexts/{id}/…` route now takes the server-minted
  UUID from the `id` column of `GET /contexts` — a non-UUID path
  segment is a 400 `invalid_argument`, and no route resolves a name.
  Contexts are created with `POST /contexts` (body `{"name", …}`; the
  response is the directory row with the minted `id`) — `PUT
  /contexts/{name}` is gone, and with it the name-uniqueness conflict:
  creating a duplicate display name mints a second, distinct context
  (issue #961 decision 1). `GET /contexts` sorts and pages by `(name,
  id)` (`after` + new `after_id`), and rename changes only the `name`
  column — the id, and so every path and cursor, never moves. Name
  boundaries that stay until #965/#966 keep working on display names:
  cross-search `contexts` bodies, group member lists, and grant
  allow-lists (an ambiguous name is its own 409/403,
  never silently resolved). MCP `context` tool arguments now take ids
  (`create_context` takes `name`; argument renames are #967), CLI
  `--context`/CONTEXT arguments take ids, and the SDKs follow:
  `client.context(id)` / `contexts.create(name=…) -> row`,
  `DirectoryEntry.name`, and `after_id` paging. Single-context search
  responses report `plan.contexts` by display name, matching hits and
  the cross paths.
- **Breaking (on-disk format) — a `context`'s files are named by a
  server-minted id, not its name** (#963, ADR 0045): every `context`
  gets a UUID v4 at create; the data directory's file stems are that
  id, and the display name lives in `{id}.meta.json` (`id` and `name`
  fields, recorded on every sidecar write). A data directory written
  by an earlier release is refused at boot with a migration message —
  import a v0.9.7 export into this build (see *Upgrading from 0.9.7*).
  Names are display strings and no longer unique by construction
  (issue #961 decision 1). `POST
  /contexts/{id}/rename` is now a sidecar write plus an index move:
  no file moves, no durable rename marker, no boot resume, and a
  renamed context stays loaded. `taguru inspect` reports the id/name
  sidecar states (a pre-id or copied-family sidecar is a failure; a
  missing one degrades to the stem as a display fallback).
- **Breaking — the per-key grants environment variable is
  `TAGURU_KEY_GRANTS`, not `TAGURU_KEY_SCOPES`** (#959): the value
  shape is unchanged (`{"name": "role" | {"role": …, "contexts":
  […]}}`), and so is everything it configures — only the variable
  name changed, so `--config` files and deployment secrets must rename
  the key on upgrade; the server does not read the old name as a
  fallback, and a deployment that still sets it refuses to boot (a hot
  reload keeps the previous table) rather than run with no grants.
  Terminology throughout the codebase and docs now reserves
  "scope"/"scoped" for the context-range portion of a grant (as in "a
  context-scoped key") and uses "grant"/"granted" for the whole
  concept (role plus context range) — so, for example, "an unscoped
  key" is now "a key with no `TAGURU_KEY_GRANTS` entry". The
  keyring-reload audit line's field for keys whose grant changed is
  `regranted`, not `rescoped`, and the boot log's granted-key-count
  field is `granted`, not `scoped`.
- **Breaking — a `context` row and a `group` row name their own key
  `id`** (#851): `GET /contexts` / `GET /contexts/{id}` and `GET
  /groups` / `GET /groups/{id}` answer `{"id": …, "name": …, …}`, where
  the row's own key used to be `name`. The `id` is the minted UUID
  (#963, #994) and `name` is a separate display column (#964, #995).
  Both SDKs' `DirectoryEntry` and `GroupEntry` carry both fields;
  `taguru export --url` reads `id`. Rides this release's
  `http_contract: 2`. Not changed: resolve candidates' `name` and the
  other `name` fields that name concepts or labels.
- **Breaking — the change feed's events say what they are in `type`,
  not `kind`** (ADR 0042 §3.4): `GET /contexts/{id}/changes` answers
  `{"seq": …, "type": "associations_added", …}`. Same values, same
  extra fields per type; both SDKs' `ChangeEvent` rename the field to
  `type`. Rides this release's `http_contract: 2`.
- **Breaking — `http_contract` is 2.** The #937 series changed the
  schema document's body (ADR 0043) and, below, removes three
  `GET /version` fields — breaking under ADR 0005 §4, so the contract
  revs once for the series (ADR 0044). `GET /version` answers
  `{"current": 2, "supported": [2]}`; both SDKs of this release declare
  `SUPPORTED_HTTP_CONTRACTS` as `2` alone, so an SDK of this release
  against a server of an earlier one (or the reverse) raises
  `IncompatibleServerError` at its first request, naming the side to
  upgrade — upgrade server and SDK together, as every release already
  asks. The `GET /version` probe still fails open when the endpoint is
  missing or unreadable.
- **Breaking — `GET /version` reports the record format once, as
  `record_formats`; `batch_formats`, `schema_formats`, and
  `communities_formats` are gone** (ADR 0044, #937). Every JSON / JSONL
  record now carries the one `version` date, so the three dimensions
  had become three spellings of one value; `image_formats` is unchanged.
  `taguru import --url` and `taguru export --url` both read
  `record_formats` before a byte moves and refuse, naming both sides,
  when the server does not read (or write) this build's record format —
  including a server that reports no `record_formats` at all. The same
  block appears in `GET /protocol` and the MCP `initialize`
  instructions.
- **Breaking — every record that used `kind` to say what it is now
  says so in `type`** (ADR 0042 §3.4, #937 step 5): the extract
  diagnostics sidecar (`run` / `chunk` / `attempt` / `segment`), the
  extract trace (`segment` / `redaction` / `structure` / `chunk` /
  `overview` / `chunk_context` / `piece` / `item` / `loss` / `steering`
  / `paragraph` / `uncovered`), the attempts log (`segment` /
  `settings` / `system` / `attempt` / `move` / `replay` /
  `replay_summary`), the benchmark runs file's rows (`segment` /
  `chunk` / `attempt` / `cell`), `differences.jsonl`'s rows, `taguru
  evaluate compare`'s per-case rows (`improved` / `regressed` / `added`
  / `removed`), and `taguru inspect attempts --json`'s `type:
  "attempts"`. `kind` stays where it is a sub-classification (an alias
  line's `concept` | `label`, a locator's `page`, an evidence
  candidate's lane). Readers of the attempts log, the trace, and the
  runs file (`--replay`, `inspect attempts`, `benchmark compare`,
  `scripts/extract_metrics.py`) read `type` only — a file written
  before this release is skipped record by record, and the pre-#904
  `document` record name and `document_id` column are no longer read
  either.
- **Breaking — a data directory holding a schema installed by an
  earlier release does not boot, and the schema document's shape
  changed for every caller** (ADR 0043, #937). The document — the body
  of `PUT /contexts/{id}/schema`, MCP's `put_schema` /
  `validate_schema` arguments, and `{stem}.schema.json` at rest — opens
  with `"type": "schema"` and carries the shared format `version`:
  `{"type": "schema", "version": "2026-10-01", "mode": …}`. `version`
  may be left off (it then means the running server's own) and whatever
  installs is stored and served with it stated; `"schema": 1` is no
  longer read anywhere. No conversion exists. To carry an installed
  schema across, rewrite `{stem}.schema.json` to open with
  `"type": "schema"` in place of `"schema": 1` and set `schema_digest`
  in `{stem}.meta.json` to the sha256 of the rewritten file — or save
  the document with `GET` before upgrading and `PUT` it again after.
  `GET /version` reports the date under `schema_formats`; both SDKs'
  `SchemaDocument` replace `schema` with `type` and an optional
  `version`.
- **Breaking — a `::communities` or `::consolidation` artifact built by
  an earlier release has to be rebuilt** (ADR 0042, #937 step 4). The
  derivation records stored inside those contexts, and the header line
  of `GET /contexts/{id}/communities`, name their `type` and the
  format `version` like every other record: `{"type": "communities",
  "version": "2026-11-13", "context_id": …}` opens the analysis stream
  (`taguru_communities` is gone — the `type` column is what frees the
  name its own `communities` count already held), the stored manifests
  are `{"type": "communities_manifest", …}` and `{"type":
  "consolidation_manifest", …}`. A manifest stored before this release
  names no `type`, so `search_communities` answers 409 for that context
  until it is rebuilt; `taguru communities` / `taguru consolidation`
  treat such a manifest as incomparable and rebuild, paying the LLM once.
  The source context is untouched. `GET /version` reports the date under
  `record_formats`.
- **Breaking — a benchmark results directory started by an earlier
  release can no longer be resumed, compared, or searched, and a
  models file written for one is no longer read** (ADR 0042, #937 step
  3). The six benchmark files name their kind in a `type` column and the
  file format's revision in a `version` date: `{"type":
  "benchmark_models", "models": […]}` (hand-written — `version` may be
  left out), and `benchmark_manifest`, `benchmark_runs`,
  `benchmark_measurements`, `benchmark_differences`,
  `benchmark_retrieval`, each always written with `"version":
  "2026-10-01"`. The integer stamps (1–3) and `manifest.json`'s `1..=N`
  range acceptance are gone: only this build's revision is read. The
  header line of `runs/*.jsonl` and of `differences.jsonl` no longer
  carries `kind: "header"` — it names its `type` instead. With old
  manifests refused outright, the pre-#904 field names they were still
  read under (`documents`, `document_id`, `documents_root`,
  `document_order`) are no longer accepted either.
- **Breaking — eval sets, thresholds files, and evaluation reports
  written for an earlier release are no longer read** (ADR 0042, #937
  step 2). Each names its kind in a `type` column and the file format's
  revision in an optional `version` date, as the import stream's records
  do: `{"type": "eval", "name": …}` on line 1 of `eval.jsonl`,
  `{"type": "evaluate_thresholds", "aggregate": …}`, `{"type":
  "evaluation", "version": "2026-10-01", …}` for `evaluation.json`, and
  `{"type": "evaluation_changes", "version": …}` as `changes.jsonl`'s
  header (which no longer carries `kind: "header"`). The two files a
  person writes may leave `version` out. `taguru evaluate compare`
  reads only this build's revision, so a `BASE` report saved by an
  earlier release has to be produced again; the header's `base` / `head`
  no longer echo an `evaluation` stamp, and the stamp-mismatch warning
  is gone with it.
- **Breaking — source files, exports, and group files written by an
  earlier release are no longer read, except a v0.9.7 export as
  migration input** (ADR 0042, #937 step 1; ADR 0057 for the exception
  — see *Added*). A record now states three facts in three columns:
  `type` (what it is), `version` (the file format's revision, as a
  date), and `id` (which one). The source file header is `{"type":
  "source", "version": "2026-11-13", "id": "docs/a.md", "context_id":
  "<uuid>"}` — `taguru_batch` is gone and the header's `source` is `id`;
  a `group` record is `{"type": "group", "id": "<uuid>", "name": "kura",
  …}`; a `schema` record is `{"type": "schema", "context_id": "<uuid>",
  …}`. `version` may be omitted, and then means the running build's own
  revision; everything taguru writes carries it, and any other date is
  refused by name. A v0.9.7 source file or export imports through
  `taguru import` / `POST /import` (see *Upgrading from 0.9.7*); any
  other earlier file must be re-extracted or exported again with this
  build. `GET /version` reports the date under `record_formats`.
- Wording (#851 wave 5, #935): the JSONL file `taguru extract` writes
  for one source, and a stream of them, are called a source file and a
  source stream — `batch` no longer names them in `--help`, CLI output
  (`import: 2 of 2 source(s) applied …`, `not a source file header`,
  `source file 2 of 2 … refused`), MCP tool descriptions, the docs, and
  the SDK READMEs and docstrings. Nothing on the wire changed: the
  `taguru_batch` header key, the `batches` / `failed_batches` /
  `durable_batches` response fields, and the SDK names
  `import_batches` / `importBatches` / `BatchApplyResult` stay, and
  `batch` keeps its other meaning (many associations written in one
  call).
- Record keys briefly dropped the `taguru_` prefix (ADR 0041, #933) —
  `group: 1`, `eval: 1`, `benchmark_models: 1`, and the rest — and were
  replaced again before any release by the `type` / `version` / `id`
  columns of the ADR 0042 entries above, which supersede ADR 0041. No
  release ever wrote ADR 0041's spelling, and neither it nor the
  `taguru_*` one is read.
- Terminology (#851 wave 3, #930): the unit that fails extraction is
  the segment, and the wording now says so — `extract --help`, the
  stderr lines at the split floor, docs/extract.html,
  docs/long-running.html, and the LangChain SDKs' docstrings and
  READMEs read "the segment fails" / "failing the segment" where they
  said "source". `source` keeps its one meaning (the origin an
  association cites). No key, flag, SDK name, or prompt changed.

- **TypeScript SDK toolchain: TypeScript 7, oxlint, no Stryker** (#1021,
  ADR 0051). Both SDK packages and the LangChain examples build with
  TypeScript 7. Lint moves from ESLint to oxlint (the same
  typescript-eslint `recommended` rules, plus oxlint's `correctness`
  category). Stryker and the `typescript-mutation` CI job are removed;
  the Python SDK's mutation gate stays. TypeScript 7 has no compiler
  API, so the published type declarations now come from `tsc` instead
  of tsup's `--dts`: `dist/` holds one `.d.ts` per module instead of one
  bundled file per entry point. The `types` paths and the exported
  types are unchanged.

### Fixed

- **`taguru communities` no longer reuses a summary a torn run
  overwrote.** A run that stopped after rewriting a positional id's
  summary but before its manifest left the old manifest pairing that id
  with a fingerprint whose text was gone; the next run reused the other
  cluster's text under the old fingerprint, so a hit served one
  community's text with another's fingerprint until the content
  changed. A summary is now reused only when its own
  `community-fingerprint:` tag matches (or it predates the tags);
  otherwise it is re-summarized like a missing one (ADR 0056).

- **`taguru router` answers like one instance on refusals.** A
  `/contexts/{id}` path whose decoded id is not a context id (say
  `..%2F..%2Fhealth`, which passed the dot-segment check) is refused
  with the single instance's 400 before any shard is probed, instead of
  steering the owner probe onto another shard endpoint and answering
  409. A context-scoped key naming an in-grant id no shard holds beside
  an existing id outside its grant gets 403, not the first id's 404, on
  the cross-context searches and on `PATCH /groups/{id}`'s member
  deltas, even when that id's owner is already cached. `POST /contexts`
  refuses the caller (401, a context-scoped key's 403) before the
  router's own refusals of a body without a usable name or a name no
  shard owns: the router first puts an empty-name create, which no
  shard can apply, to a shard (the caller's body itself never goes
  there).

- **Storage hardening.** A `.ctx` family whose stem is not a canonical
  context id is refused at boot as pre-id data, with the migration
  message; before, with a missing sidecar, it registered under an id no
  `/contexts/{id}` path could address. The replica tailer skips such a
  family and `taguru inspect` fails it (status `pre_id_stem`). `taguru
  inspect` matches import markers against context ids, so a live
  half-finished import is reported as a warning instead of being
  dismissed as an orphan. Two concurrent renames of one context can no
  longer leave a stale name row (the context listed twice). A same-id
  create (an import header's id, a derived analysis id) refuses while a
  delete of that id is still unlinking, and clears anything a partially
  failed delete left behind (`.deleted` marker, WAL lanes, schema file,
  import markers), so the next boot no longer deletes the recreated
  context or replays the old WAL into it. Name lookups for metrics and
  the replica tailer no longer wait on a context's lock while holding
  the registry lock, so one slow load cannot stall every lookup.

- **Earlier format revisions on disk no longer fail hard.** A
  `{stem}.schema.json` stamped `2026-09-17` or `2026-10-01` loads (the
  document's shape is unchanged) instead of refusing the whole boot, and
  `taguru communities` / `taguru consolidation` treat a manifest from an
  earlier revision as incomparable and rebuild instead of erroring.

- **The router no longer charges every proxied call twice against the
  shards' rate limits.** It caches which shard owns each context id,
  learned from its ownership probe or from a create made through the
  router, and forgets the entry when the owner answers 404 or 409, when
  the context is deleted through the router, and on every route-map
  reload. A steady-state call costs the owning shard one request, as on
  a single instance; only the first request naming an id probes every
  shard, and `group` writes and imports still probe, because they decide
  where data lands. `POST /groups` with `"id": null` now gets a
  router-minted id on every shard like an omitted id — before, it
  created the group on the first shard only, under that shard's own id.
  The mid-move-stray 409 now tells the operator to delete the stray copy
  on its shard, since the router refuses that DELETE too.

- **LangChain:** the TypeScript `TaguruRetriever` again searches
  `context_id` when it is combined with `context_ids`/`group_ids`,
  leading the target list and serving as the fallback when the group
  directory cannot be read — matching the Python retriever. The
  ingesters' context lookup returns `None`/`null` only when no context
  carries the name; any other listing failure (403, 503, transport) now
  propagates, so the S3 connector's retract/mirror sweep and
  `refresh_embeddings` report the real cause instead of "context not
  found". Dry runs still render NDJSON when the context directory cannot
  be listed.

- **Documentation and examples address contexts by id throughout.** The
  `http_benchmark` example creates its scratch context with `POST
  /contexts` and uses the minted id (it panicked on its first request).
  The Python snippets in the long-running and local-RAG guides look the
  id up by name before calling `client.context(...)`. The LLM manual
  (`GET /protocol`) shows the schema document as `{type:"schema",
  version?, …}`, single-context recall's `plan.context_ids`, `{context_id,
  context_name, …}` search plan entries, and the `explain_resolve_label`
  tool; MCP's `rename_context`/`get_context` descriptions no longer
  speak of names; the deployment and troubleshooting guides say a
  pre-0.10 data directory refuses to boot and link the upgrade path.

- The `--config` watch no longer misses a key rotation that lands
  between boot's read of the file and the watch's first read (#942):
  its change baseline is now the digest of the bytes boot applied, the
  way the router's map watch already seeded itself, instead of a fresh
  read of its own. Before, such a rotation became the baseline and was
  never applied until the file changed again — silently, with the
  pre-rotation keys still armed.

### Security

- Dependency advisories: `rustls` 0.23.46 (RUSTSEC-2026-0346 through
  0349), `rustls-webpki` 0.103.16 (RUSTSEC-2026-0382), `webpki-roots` /
  `webpki-root-certs` 1.0.12 (RUSTSEC-2026-0381 / 0383), `quinn-proto`
  0.11.19 (RUSTSEC-2026-0338 through 0342), and `tokio` 1.54.1
  (RUSTSEC-2026-0386). In the TypeScript SDK workspace (dev and
  transitive dependencies): `vite` 8.3.8, `zod` 4.6.7, `source-map-js`
  1.2.2, `fast-uri` 3.1.9, `qs` 6.17.1, `fast-xml-parser` 5.12.0, and
  `vitest` 4.1.12. `minimatch` (GHSA-g3hv-75wg-m249, Dependabot #162)
  is gone from the TypeScript SDK workspace: no release of the dev
  tools that pulled it in (ESLint, typescript-eslint, Stryker) allowed
  the fixed 11.x, so those tools were removed (#1021).

## [0.9.7] - 2026-09-15

A sensitive-content gate release. `extract --redact` masks secrets and
pattern-recognisable personal data before anything reads the segment —
the prompt, the passage, every checkpoint, trace, and attempts-log
record see the same masked text — `import --refuse-sensitive` refuses a
batch that carries a match, naming the path and the rule but never the
text, and `--redact-rules FILE` extends the built-in rule set with your
own (ADR 0038, #881–#884; the built-ins are `redact2` after #917 closed
the environment-variable form of a secret). Around it: `taguru inspect`
reads an attempts log piece by piece (ADR 0037, #850); `extract` detects
runaway output (ADR 0035), grounds its prompt in the segment's own text
and allows an empty answer, cites the paragraph that states a fact,
removes a name written with an ideograph the segment never uses (ADR
0039), judges Latin-script names by whole words (ADR 0036), and names
the failed piece; `import`, `evaluate`, and `anchoring` refusals name
what they are about. **Breaking**: `extract`/`benchmark` say "segment"
where they used to say "document" for the one input file a call reads
(ADR 0040, #903/#904); `PROMPT_VERSION` 5 → 6. A codebase-wide audit's
fixes ship alongside (#917–#925): a router path-traversal and a
group-cap bypass closed, `taguru-code sync`'s anchor validated before
it reaches git, `benchmark` forwarding `--redact` to every cell, one
`extract` per `--out`, the attempts inspector joining moves by run, a
seeded BM25 hasher, and a handler panic's 500 no longer echoing its
payload. **On-disk format change**: additive only — new manifest,
checkpoint, and sidecar fields, sidecars written as `kind: "segment"`
with the old spelling still read — older files load; the prompt and
rule-set version bumps re-extract already-extracted segments once.

### Added

- `--redact-rules FILE` for `extract --redact` and `import
  --refuse-sensitive` (ADR 0038 §3.1/§3.5, #884): your own rules on top
  of the built-ins — one `name<TAB>regex` per line, `#` lines ignored,
  applied after the built-ins in file order; a name is `[a-z0-9_]+` and
  may not repeat a built-in's; a bad line (no tab, bad name, duplicate,
  empty or invalid pattern) is a usage error naming the line. The
  file's full SHA-256 joins the redaction version
  (`redact1+<64 hex>`, `redact1:pii+…`), so editing the file
  re-extracts. `TAGURU_EXTRACT_REDACT_RULES` is extract's default. The
  file needs `--redact` (extract) / `--refuse-sensitive` (import) on.

- `import --refuse-sensitive` (ADR 0038 §3.4, #883): the same rules
  `extract --redact` masks with (every built-in of both groups) run over
  each batch's passage, association subject/label/object, alias
  spellings, and questions before it is applied offline or packed for
  `--url`. A hit refuses the batch by path and rule — `batches[3].passage:
  sensitive: email (paragraph 2)` — never by the matched text; the rest
  of the file still applies, the summary counts the refusals, `--json`
  lists them under `failed_batches` (now on both paths), and the exit
  code is 1. Import never rewrites content: the fix is to re-extract
  with `--redact`, or edit the batch. Off by default.

- `extract --redact [secrets|pii]` (ADR 0038, #882): masks secrets (AWS,
  GitHub, OpenAI, Slack, Google keys; PEM private-key blocks; JWTs;
  credential assignments; `Authorization:` headers; URL userinfo) and
  pattern-recognisable personal data (e-mail, phone numbers, 個人番号,
  payment cards) in the document before anything reads it — the
  prompt, the passage, the checkpoint, the trace, and the attempts log
  hold `«redacted <rule> <hex>»` and never the text. Accounting names
  rule and paragraph only (stderr line, `N redacted` on the report
  line, `redaction` trace records, a dry-run note); the rendered batch
  is scanned with the same rules before it is written, and a placeholder
  copied into a subject/object/alias is removed as not an entity.
  `TAGURU_EXTRACT_REDACT` is the default; the rule-set version is a
  computation input (manifest/checkpoint/settings field `redaction`,
  `""` when off, so existing entries keep matching). With redaction off
  and a non-loopback `TAGURU_EXTRACT_URL`, the run notes once where the
  text goes. `regex` becomes a direct dependency (already in the tree
  through jsonschema).

- `inspect`: reads an extract attempts log (ADR 0037, #850). `taguru
  inspect <out>/.extract-trace/<batch stem>.attempts.jsonl` prints one
  line per completion — chunk, piece id, the paragraphs the piece
  spans, state, cost — with the ladder's moves between them and, at the
  end, the piece worth opening; `--piece ID` / `--paragraph N` print
  that piece's attempts with the piece text as sent and the answer
  verbatim, `--json` renders the same rows as one document. Before, the
  log's `messages` were readable only through a script. No on-disk
  format change; the attempts log itself is unchanged.

- `extract`: runaway output detection (ADR 0035, #854). A
  length-limited answer whose bytes exceed
  `TAGURU_EXTRACT_RUNAWAY_RATIO` × its piece's bytes (default 8;
  `0` disables) is judged a runaway — the output is not tracking the
  input, so the escalated resend and the split rung are skipped
  (demotion under an `auto` rung is still tried) and the source fails
  immediately with both sizes named, instead of paying for rounds
  that cannot converge. The judgment lands in the attempts log as a
  `move` record, action `runaway`, with `piece_bytes`/`answer_bytes`.
  **On-disk format change**: additive only — the new move action and
  field, and a `runaway_ratio` manifest/checkpoint field recorded
  only at a non-default ratio, so existing manifests and checkpoints
  keep matching a default rerun. No response-shape change.

### Changed

- **Breaking**: `extract`/`benchmark` renamed every occurrence of
  "document" that meant the single input file one `extract` call
  reads to "segment"/"segment file" (#851, #904; ADR 0040) — the
  general English word "document" now means only the user's whole
  original file, never one of Taguru's own units. `PROMPT_VERSION`
  5 → 6: the system prompt, the user turn's `Segment '<path>'`
  preamble, and the candidates/vocabulary/chunk-context/overview
  blocks all say "segment" now, so every already-extracted segment
  re-extracts once. Trace/diagnostics/attempts sidecars write
  `kind: "segment"` (reading both `"segment"` and the old
  `"document"`), and their `segment_id`/`segment_sha256` fields read
  the old `document_id`/`document_sha256` names too.
  `taguru benchmark`'s public contract renamed in step:
  `segment.written_rate`/`segment.failed_rate`,
  `run.segments_written`, `latency.segment_wall_seconds`, the CSV
  `segment_id` column, `measurements.json`'s `segments` section,
  `manifest.json`'s `segments`/`segment_id`, `differences.jsonl`'s
  `segment_coverage`, and `retrieval.json`'s
  `segments_imported`/`segments_failed` — each reads a file written
  under the old names too.
  `BENCHMARK_MANIFEST_VERSION`/`_RUNS_VERSION`/`_MEASUREMENTS_VERSION`/
  `_DIFFERENCES_VERSION`/`_RETRIEVAL_VERSION` each bump one, per ADR
  0003 §10's range-acceptance posture (a repurposed key, not an added
  field) — no reader currently gates on the stamp. Measured
  before/after with a local model over 8 documents, one run each: zero
  regressions in write success, corrective turns, or citation validity
  (see ADR 0040 §5 for the numbers).

- `evaluate`: failed cases are named, not just counted (#865, the
  `evaluate` share of ADR 0037's survey). Under the summary line, one
  line per failing lane and case — `passage failed — case 'c1': …`, a
  structural probe whose query errored (`associations[i]`), a
  citation check the server did not resolve (source, paragraph, and
  its error code), an evidence assembly that failed — the first three
  per lane, then `... and N more`; the `wrote <out>` line now ends
  with the `evaluation.json` fields that hold every one
  (`cases[].passage.message (outcome: failed)` and its three
  siblings). The `options.limit` refusal reads `<file>: line N: case
  'x': options.limit: must be …`, the evalset loader's own shape,
  where it used to drop the file and the line. No `evaluation.json`
  format change.

- `anchoring`: every association the rates count against is now
  named (#864, the `anchoring` share of ADR 0037's survey). After the
  table, each document lists its associations that are not strictly
  anchored or cite a paragraph holding neither name — batch line,
  subject, label, object, cited paragraph, reason (`unanchored`,
  `alias-only`, `invalid locator`) — the first `--list N` per document
  (default 3, `0` for none) on stdout and every one under a new
  `unanchored` array per document in `--json`: `subject`, `label`,
  `object`, and the booleans `strict` and `with_aliases` are always
  present; `line` (the association's 1-based line in the batch file)
  is omitted only if the file could not be re-read, and `paragraph`
  and the boolean `locator_valid` are omitted together when the
  association cites no paragraph. A batch file that
  cannot be read or parsed no longer stops the run: it is named on
  stderr, listed under a new `failed` map in `--json`, the rest is
  judged, and the exit code is 1. Additive `--json` fields only —
  `scripts/extract_metrics.py --anchoring` reads the same counts as
  before.

- `import`: refusals now name the file, line, and item they are about
  (#863, the `import` share of ADR 0037's survey). `--url`: a refused
  chunk says what it carried (its one unit, or first and last, as
  `<file>: context '…' source '…'`), the server's `issues[]` are printed
  re-addressed from `batches[N].…` to that unit's file, context, and
  source with the in-batch remainder kept, a capped list ends with how
  many more the server did not list, each "never sent" tally names the
  first unit of its kind, and a lost connection names the last unit
  the server confirmed and what the unconfirmed chunk carried. A
  duplicate source, schema, or group across files names the earlier
  file (within one stream, the earlier line); a group-restore refusal
  is prefixed with the file that carried the group; the "N question /
  section / locator line(s) but no passage line" refusals and the
  association-names-a-paragraph refusal name the first such line and
  the batch header's line. Offline, a strict schema refusal lists
  every issue instead of the wire's first 20 — the wire keeps its cap,
  and its `issues_total` now carries the true count where it used to
  equal the capped length. No response-shape or on-disk format change.

- `extract`: the mechanical pass now removes an association whose
  label, subject, or object — or an alias whose spelling — uses an
  ideograph outside JIS X 0208's repertoire that the document never
  writes (ADR 0039, #813): `适用法律` for a document that says
  `適用法律`, a multilingual model's simplified-Chinese rendering that
  `query`, `resolve`, and the label reuse vocabulary would treat as a
  second label. Removed with ADR 0013's accounting (the stderr line
  names every offending field and character, the report line counts
  it, the trace's `loss` record carries the item), never corrected. A
  document that uses the character itself clears it, so a Chinese or
  Korean document, or a Japanese one quoting either, is untouched.
  Measured on the #780 runs: 10 of 2,813 labels, 0 of 5,272 names,
  every one a simplified-Chinese spelling. Not a fingerprint input —
  manifests and checkpoints are unchanged and nothing re-extracts. No
  response-shape or on-disk format change.

- `extract`: the system prompt's citation rule now names the paragraph
  to cite — the one whose sentences state the fact, never a
  heading-only paragraph such as `[3] ## Abstract` (#812). Under the
  old wording a model represented a section by its heading's number:
  in the #780 baseline 53% of the paper corpus's citations pointed at
  `## Abstract` with the fact one paragraph down, which lowered
  `taguru anchoring`'s locator validity and made the trace's cited
  text a heading. Re-extracting the ten-paper corpus under the new
  wording: 9 of 10 documents cite no heading at all, 12% overall
  (one document still cites its heading deterministically).
  `PROMPT_VERSION` 4 → 5, so already-extracted documents re-extract
  under the new wording instead of being reused. No response-shape or
  on-disk format change — the manifest and the attempts log's
  `settings` record carry the new number. Both LangChain producers
  (`sdk/python-langchain`, `sdk/typescript-langchain`) now mirror the
  Rust prompt at 5 — they had stayed at 3, so they also gain #852's
  text-alone and empty-answer rules — and their checkpoints re-extract
  likewise.

- `anchoring`: the `--help` text and docs/extract.html now say how to
  read the strict rate (#806) — within one document type, never
  across types. A document whose subject appears only in the title
  while its facts sit in table rows (a specsheet) cannot satisfy
  "subject AND object in the cited paragraph" for an association that
  cites its row, however faithful, so its near-zero strict rate is the document's
  shape showing through, not a hallucination floor; locator validity
  and `with_aliases` carry the cross-type comparison. No output or
  format change.

- `extract --candidates`: docs/extract.html now says where the list
  earns its keep (#808, measured over the 63-document verification
  corpus): Japanese and mixed-script text, where stray Latin fragments
  take at most 6 of the 100 slots and push nothing out; on
  Latin-script prose the cap fills within the first 1–2 KB with
  ordinary English words, so the list is the document's first hundred
  distinct words. Docs and code comments only: the segmentation, the
  candidate block, the manifest value, the on-disk formats, and the
  response shapes are unchanged. The short-token and lowercase-token
  filters the issue proposed were measured (each moved the cap by
  ~150 bytes while dropping real names such as `OS` and `rg`) and
  not adopted.

- `extract`: a failed document's stderr line now names the piece that
  failed and points at its records (ADR 0037, #850). After the `chunk
  K/N:` clause comes `piece <12 hex> (paragraphs a–b, N B):` — the
  innermost piece the ladder was working on, not the chunk it was cut
  from — and the line ends with `— records: <attempts log> (taguru
  inspect '<attempts log>' --piece <id>)` — the command's path
  shell-quoted when it needs it — and, under `--diagnostics-out`,
  `, diagnostics: <path>`; each part appears exactly when its file
  exists (the sidecar's path is shown even with the attempts log
  off). A checkpoint file that cannot be read, or one written under
  other settings, is now said on stderr (`ignoring an unreadable
  checkpoint at <path>: <error> — every unit of this document
  re-extracts` — an unparseable file has no unit count to give — /
  `checkpoint at <path> was written under different settings — N
  unit(s) re-extract`) instead of silently re-billing the document.
  Message texts behind the prefix are unchanged; no on-disk format
  change.
- `extract`: the mechanical occurrence check (ADR 0013) judges a
  subject/object written entirely in a Latin-style script — no
  ideograph, kana, or hangul in it — by whole words and word stems
  instead of shared character pairs (ADR 0036, #853). The pair rule
  was calibrated on ideographs and let nearly any English phrase pass
  against English text (90% of fabricated phrases on the verification
  corpus; 0.8% now), so an object built from words the input never
  uses — the #783 `a permanent position` shape — is now removed with
  the usual accounting even when the chunk or its context block is
  English. Names holding an ideograph are judged exactly as before;
  runs with digits or symbols (`20→100`, `v1.2`) keep the pair rule.
  Measured cost on every accepted answer in the corpus: 0.85% of
  names newly removed, all English renderings of a Japanese document,
  the prompt's own words used as objects, or paraphrase sentences.
  `--coverage` inherits the rule and may flag more sentences in
  English documents (report-only). Not a manifest input — already
  extracted documents are not re-extracted. No response-shape or
  on-disk format change.
- `extract`: the system prompt now states two ground rules the model was
  previously left to infer — extraction draws on the document's text
  alone (no outside knowledge, no subject/object words the document
  never uses), and an empty `associations` array is a valid answer for
  a piece with nothing to extract. A near-empty piece could otherwise be
  padded with fabricated associations until the output cap, failing the
  whole document (#852). `PROMPT_VERSION` 3 → 4, so already-extracted
  documents re-extract under the new wording instead of being reused.
  No response-shape or on-disk format change — the manifest and the
  attempts log's `settings` record simply carry the new number.

- Performance, no behavior change: `resolve`/embedding-refresh
  glosses select their few heaviest facts in O(degree) instead of
  sorting a hub concept's whole edge list; the background hydration
  fill fetches pending families in parallel like the boot preload
  instead of one at a time; `extract --coverage` tests each distinct
  name once per sentence instead of once per triple.

### Fixed

- `taguru router`: group writes (`PUT`/`PATCH /groups/{name}`) now
  judge the per-request member cap (1000) on the whole
  `contexts`/`add_contexts`/`remove_contexts` list before splitting it
  per shard — each shard's slice used to pass its own cap, so the
  intended hard limit scaled with the shard count. A member that is
  not a string is refused in the shard's own extractor shape instead
  of being dropped in silence, and a body that is not a JSON object is
  refused with `invalid_argument` instead of a router panic (500) —
  the one deliberate divergence from a single instance, which reads a
  JSON array as a positional struct (a serde artefact); refusing is
  what lands nothing on any shard.

- `taguru inspect <stem>.attempts.jsonl`: a resumed segment's later run
  restarts `attempt_seq` at 1 in the same appended log, and the text
  view joined each ladder move to the attempt it followed by that
  number alone — so run 2's moves printed under run 1's `#1` and run
  2's own `#1` showed none. Moves now join by `(run_id, seq)`; a
  `corrects #N` / `replayed from #N` reference into another run says
  `(run <id>)`; and a log holding several runs prints a `— run <id> —`
  marker where each run's rows begin. `--json` gains `run_id` on every
  attempt row and `after_run` on every move (additive; the existing
  fields are unchanged).

- `taguru extract`: one run per `--out` at a time. The manifest and
  every segment's checkpoint file are rewritten whole from an
  in-memory copy, so two runs on one `--out` (an operator re-invoking
  a still-running command) each silently discarded what the other
  recorded — a unit re-extracted on the next resume, a segment
  credited to the wrong batch — with no error on either side. The
  second run is now refused up front, naming the directory
  (`output directory … is held by another taguru process`), via an
  advisory `.extract.lock` that dies with its holder. `--dry-run`
  takes no lock. `taguru benchmark` is unaffected (every cell has its
  own `--out`).

- Local embeddings (`fastembed`): inference output passes the same
  finiteness gate the HTTP provider applies at its boundary. A NaN or
  ±inf component used to pass the vector store's width-only check and
  sit in the live store as a row every similarity ranked at one
  extreme, served as the top match until a disk reload refused it; it
  is now a named embedding failure.

### Security

- `extract --redact` / `import --refuse-sensitive`: the built-in
  `credential_assignment` rule never matched the environment-variable
  form of a secret (`DB_PASSWORD=…`, `AWS_SECRET_ACCESS_KEY=…`,
  `GITHUB_TOKEN=…`, `client_secret: …`) — its `\b` treated the `_`
  before the keyword as word-internal — and `url_userinfo` skipped an
  uppercase scheme (`HTTPS://user:secret@host`). Both now match; a
  keyword continuing into a longer identifier (`max_tokens:`,
  `tokenizer:`) still does not. The rule set is now `redact2` (ADR
  0038 §3.1/§3.5), so every document extracted under `--redact`
  re-extracts on its next run instead of reusing `redact1` output.
  No response-shape or on-disk format change.

- `taguru router`: a dot segment in a context-scoped path
  (`POST /contexts/sake/../../import`, raw or percent-encoded) is
  refused with `invalid_argument` before any shard is consulted. The
  proxy forwarded the inbound path verbatim and the outbound URL parse
  resolved the dot segments, so the request reached shard-of(`sake`)
  as `POST /import` — past the router's per-batch routing, onto any
  endpoint or unmapped context that shard hosts. No change for paths
  without a dot segment.

- `taguru-code sync`/`watch`: the sync anchor read from
  `.taguru/code-sync.json` is refused unless it is a git object name
  (4–64 hex digits) before it reaches `git diff` as a positional
  argument. A hostile branch that committed a `code-sync.json` with
  `"commit": "--output=.git/hooks/pre-commit"` could otherwise make
  git write a diff of its own choosing to any path the process can —
  a hook included. A refused anchor degrades to the full re-sync a
  garbage-collected anchor already takes, and says so.

- `taguru benchmark extract`: `--redact [secrets|pii]` and
  `--redact-rules FILE` (ADR 0038), forwarded to every cell. Every
  cell's `TAGURU_EXTRACT_*` environment is scrubbed and re-pinned on
  purpose (issue #734), but `TAGURU_EXTRACT_REDACT`/`_REDACT_RULES` —
  and the seven knobs added to extract since (`CHUNK_BYTES`,
  `CHUNK_CONTEXT`, `ESCALATION_FACTOR`, `RUNAWAY_RATIO`,
  `TRACE_ATTEMPTS`, `REPLAY`, `REPLAY_FROM`) — were scrubbed without
  being re-pinned, so an operator's `TAGURU_EXTRACT_REDACT=1` was
  silently dropped from the one command that sends real documents to
  several external model endpoints, with no flag to turn it back on.
  The pinned list is now one function whose key set a test holds equal
  to `config.rs`'s inventory. The manifest's `extraction_settings`
  gains `redact`, `redact_rules_sha256`, `chunk_context`,
  `escalation_factor`, `runaway_ratio`, `trace_attempts`, and `replay`
  (all default-valued for an unredacted run; an existing results
  directory still resumes). No response-shape change.

- BM25 term hashing: the per-term bucket is no longer a public
  function of the term's bytes. The #606 finalizer is kept (it fixed
  accidental bigram clustering) and XORed with a per-index random
  seed, so whoever can write text into an index cannot choose terms
  that collide on purpose and rebuild the ~1000× lookup degradation
  deliberately. Nothing reads the map in hash order; results are
  unchanged.

- HTTP API: a handler panic's 500 no longer echoes the panic payload
  in the response body (`internal error: <panic message>`). The
  message is whatever the failing code formatted — an `expect`
  string, an index and a length, request data an `assert!`
  interpolated — and goes to the server log only; the client gets the
  same fixed sentence the router's panic handler already answered.
  Status, `code: internal`, and the error envelope are unchanged.

## [0.9.6] - 2026-08-31

An `extract` context-and-replay release. A chunk no longer arrives at
the model stripped of where it sits: `--chunk-context` prefixes each
one with the heading path in force, the units it refers to by number or
name, and the text just before it — built mechanically from the
document's own structure — and, above that, a model-written synopsis of
each unit with the cast the document has introduced so far, optionally
grounded in an existing context's own relations for the names it
already knows (`structure` / `overview` / `ingested`, the last needing
`--vocabulary`; ADR 0033 and ADR 0034, #782). And a recorded run can be
re-driven: the attempts log ADR 0025 keeps holds enough to replay a
document step by step — on this machine or another one — pinning the
system prompt and the recorded answers verbatim, with `--resume-from`
naming the step to pick up from (`--replay`, ADR 0030 and ADR 0031,
issue #781). Alongside them, a cross-cutting audit's fixes (#847): a cue
length cap on the four `resolve` endpoints, `taguru-code sync` refusing
to follow a symlink out of the repository, the overview pass honouring
`--parallel`, and three unbounded-growth or quadratic paths closed.
**On-disk format change**: additive record kinds and fields only —
older checkpoints and manifests still load, and the batch wire format
is untouched.

### Added

- `taguru extract --chunk-context structure` (env
  `TAGURU_EXTRACT_CHUNK_CONTEXT`; default `off`, today's prompt byte for
  byte): every chunk's user turn is prefixed with a chunk context block —
  the heading path in force at the chunk (`Position:`), the heading and
  opening of each unit the chunk refers to by number or name
  (`References:` — `第三条`, `前条`, `§2`, a quoted heading), and the
  paragraphs just before it (`Preceding text:`) — built mechanically from
  the document's own headings, statute articles, and minutes speakers, no
  model call, capped at a quarter of `--chunk-bytes`. Chunk boundaries
  prefer the outermost headings under the mode. The block carries no `[N]`
  label (paragraph locators and passages are untouched) and counts as
  document text for the occurrence check. Two pipeline steps are added,
  `structure` (after `read`) and `annotate` (after `plan`) — `--resume-from`
  accepts both — and the trace gains `structure` and `chunk_context`
  records under the mode. The mode is a manifest/checkpoint computation
  input (`""` = off, so existing manifests keep matching); the attempts
  log's `settings` record gains `chunk_context`. **On-disk format
  change**: additive record kinds and fields only. ADR 0033 (#782).
- `taguru extract --chunk-context overview`: the `overview` pipeline step
  (after `plan`) asks the model once per chunk, before any extraction, for
  a synopsis of each structural unit opening in the chunk and the cast it
  introduces; every chunk's block then carries `Cast:` and `Before:` (the
  synopses of the units wholly before it) between the references and the
  preceding text. The cast and synopsis lines are model output and do
  not attest a name for the occurrence check; an answer the pass cannot
  land (cut off even at the one escalated resend, refused, empty, not
  JSON) is reported and skipped, never a failed document, and recorded
  in the checkpoint as an empty answer so a resume neither re-asks it
  nor re-binds the extraction units (ADR 0034). Completions
  are `stage: "overview"` attempts records; the trace gains an
  `overview` record per answered chunk; the checkpoint file gains an
  `overview` map (answers by chunk hash, reused on resume) and
  `overview_digest` (extraction units are discarded when the overview
  they saw changed). `--resume-from overview` is accepted. **On-disk
  format change**: additive. ADR 0033 §3.5 (#782).
- `taguru extract --chunk-context ingested` (needs `--vocabulary`): the
  export's associations are harvested beside its names — each concept's
  strongest five by |weight| — and a chunk's block carries, after
  `Cast:`, a `Known:` line with those relations for every cast name (then
  every `--candidates` name) the export knows. No further model call; the
  line does not attest a name for the occurrence check (the export's
  allowlist already does). The manifest records the mode as
  `ingested:<digest of the offered relations>`, so a changed export
  re-extracts; the trace's `chunk_context` record gains `known`.
  **On-disk format change**: additive (the trace field, and the manifest
  value's new spelling under this mode only). ADR 0033 §3.2 (#782) — the
  last of the modes it specifies.

### Fixed

- The four `resolve` endpoints (`POST /contexts/{name}/resolve`,
  `/resolve_label`, and both `/explain` twins) now refuse a `cue` — and
  an `explain` `expected` — over the 1024-byte name cap every other
  free-text name is held to, with the usual `invalid_argument` refusal.
  The entry sweep behind them tests every stored spelling against the
  cue for containment in both directions with no deadline check inside
  that loop and no heavy-ops limiter in front of it, so an uncapped cue
  held a worker thread for as long as the vocabulary took to sweep. A
  cue longer than any spelling that could be stored never resolved to
  anything anyway.

- `taguru-code sync` (and the watcher's dirty-file hashing) no longer
  follow a symlink out of the repository. To git a tracked symlink is a
  blob whose content is the link target, and ripgrep — the universe this
  walker mirrors — does not follow one either; reading through it meant a
  repository carrying `notes.rs -> ../../../.env`, or a link to the work
  tree's own `.git/config`, could pull secrets from outside the checkout
  into the searchable index on nothing more than a pull and a sync. The
  same escape made through a symlinked parent directory is refused too.

- `taguru extract --chunk-context overview`: a chunk whose overview
  answer does not land is now traced as an EMPTY `overview` record
  rather than omitted. The empty answer was already what the checkpoint
  recorded (ADR 0034 §3.3), so the run that failed the ask and the
  resume that read the record back described the same document
  differently — the resume wrote a record the original run had no line
  for. Trace records only; the batch, manifest, checkpoint digest, and
  extraction results are unchanged.

- `taguru extract --chunk-context overview --parallel N` now runs the
  overview pass N asks at a time, like every other chunk completion
  `--parallel` covers within one document. The pass ignored the flag, so
  it became the phase's floor: the extraction fanned out while the
  overview ahead of it still cost one round trip per chunk. Answers are
  collected back in document order, so the merged overview and its
  digest do not depend on the fan-out; at `--parallel 1` the pass still
  polls the interrupt between chunks.

- `Context::retract_association` now prunes the source-to-edges reverse
  index as it unlinks, holding in memory the invariant an image rebuild
  already produced from the live attribution chains. Before, an unlinked
  edge kept its entry and a retract-then-reassert cycle added a second
  one every round, so a long-lived process grew the index without bound
  on churn (readers compensated, so no answer was ever wrong).

- The BM25 index no longer interns a source for an upsert that
  tombstones nothing and lands nothing. Interning is permanent until the
  full rebuild tombstone pressure asks for, which such an upsert never
  creates, so repeating one grew the index's three name tables without
  bound in a server that does not restart.

- A corrupt passage snapshot's 500 no longer carries the server's own
  filesystem path to the caller; the path goes to the log, where the
  operator reading it gets the whole story.

- `scripts/extract_metrics.py` now counts a document that failed — an
  attempts log with no trace beside it, the log ADR 0025 keeps for
  exactly this — as `failed`, apart from `documents`, with its attempts,
  ladder moves, and time/token/money cost rolled into every scope's sums
  and its quality metrics left empty; the document table marks the row
  `(failed)`. Before, such a document was silently absent from every
  table (an out-dir holding only failures answered `no traced documents
  found`), so lost cost and move counts were understated. Additive
  `failed` keys in the JSON report; the markdown tables gain a `failed`
  column. #807.

- `taguru extract --vocabulary DIR` and `taguru anchoring --vocabulary DIR`
  read the directory's `*.jsonl` files only — sorted by name,
  non-recursive, the rule `taguru import DIR` and `taguru anchoring DIR`
  already read by — instead of every regular file. A previous extract's
  `--out` directory can now be handed back as vocabulary: its batches are
  read, and its `.extract-manifest.json`, `.extract-checkpoints/`,
  `.extract-trace/`, and any other non-`.jsonl` file are ignored; before,
  the manifest sidecar was parsed as a batch stream and failed the run at
  startup. A directory with no `.jsonl` fails as `no .jsonl files under
  DIR` (was `the directory holds no files`). #805.

### Changed

- `taguru extract`: the Stage 2 cross-chunk corrective turn now climbs
  the output-cap ladder — a corrective answer that ends at
  `--max-output-tokens` is resent once at the escalated budget
  (`TAGURU_EXTRACT_ESCALATION_FACTOR` ×, as ADR 0019 already does for
  Stage 1), and a correction cut off even then (or with no budget
  configured) is treated as leaving its issues standing: an alias issue
  is removed with ADR 0022's accounting and the document lands, any
  other standing issue still fails the source. Used to fail the source
  on the first cut-off — the #780 ripgrep README reproducer. The resend
  writes an `escalate` move record (ADR 0029) naming the cross-chunk
  correction; **no on-disk format change** (additive use of existing
  record kinds). ADR 0032 (#811).

### Added

- `docs/extract.html` gains "The pipeline" section naming `taguru extract`'s
  steps (`read`/`plan`/`steer`/`prompt`/`call`/`parse`/`validate`/
  `reconcile`/`merge`/`render`/`verify`) as a public, extensible contract —
  ADR 0030 (#814) — plus a "by step" index into the existing trace/attempts
  records. No behavior change; no on-disk format or response shape change.
- `docs/extract.html` gains "Replaying a recorded run", the contract for
  satisfying a completion from the attempts log instead of a live model
  call — matching key, `--replay {auto|strict|off}`/`--replay-from`, file
  safety, manifest/checkpoint bypass, system-prompt pinning, and running
  the model call on one machine and replay on another — ADR 0031 (#815).
  Documents a contract only; the flags land in #781's later children. No
  behavior change; no on-disk format or response shape change.
- The attempts log's `attempt` record gains `rung` (the structured-output
  rung a completion was asked under; absent off the ladder), and a new
  `settings` record lands once per document right after `document` — a
  diagnostic snapshot of the run's compute inputs, mirroring what the
  manifest/checkpoint fingerprint checks, never a computation input itself
  or a replay matching key; `settings.rung` is also absent off the ladder
  — ADR 0031 §3.2/§3.9 (#817). **On-disk format change**: additive fields
  and a new record kind in `--out/.extract-trace/*.attempts.jsonl`; a
  reader filtering on known `kind` values is unaffected.
- `taguru extract --replay {auto|strict|off}` (default `off`) /
  `--replay-from DIR` (default `--out/.extract-trace`) satisfy completions
  from a prior run's attempts log instead of a live call — `auto` falls
  through to a live call when nothing matches; `strict` fails the document
  instead, running with no `TAGURU_EXTRACT_URL` at all (`TAGURU_EXTRACT_MODEL`
  stays required). Bypasses the manifest skip and the checkpoint store while
  replaying; matching is by exact conversation content, never by piece or
  attempt number, so a genuinely changed request always falls through to a
  live call on its own. A `settings` record recorded under different
  settings than the current run is named field by field on stderr — a
  hint, never a gate — ADR 0031 (#818, #819). **On-disk format change**:
  two new record kinds (`replay`, `replay_summary`) in
  `--out/.extract-trace/*.attempts.jsonl`, written only under `--replay`.
- `docs/extract.html` gains "Recording here, replaying there": the two-machine
  procedure `--replay strict` with no `TAGURU_EXTRACT_URL` is for (extract
  where the model is, carry the documents/`.extract-trace`/`--schema`,
  replay where it isn't) — ADR 0031 §3.8 (#820).
- `--replay` pins a document's system prompt verbatim from its attempts log
  when the log names exactly one distinct `system` record, instead of
  recomputing it — so replaying document two of a multi-document run no
  longer depends on this run's own vocabulary accumulation matching the
  original's (ADR 0031 §3.6, #821). A pinned prompt whose hash differs from
  what this run would have recomputed is reported once on stderr; a log
  naming more than one distinct `system` record is also reported and falls
  back to recomputing, never guessing which one applies. The trace's
  `steering` record gains `system_sha256` (the system prompt actually sent,
  by hash) and `pinned_from` (the run_id it was pinned from; absent when
  this run computed its own).
  **On-disk format change**: two additive fields on the `steering` record in
  `--out/.extract-trace/*.jsonl` (the trace).
- `taguru extract --resume-from STEP` selects a `--replay` mode by naming
  one of ADR 0030's pipeline step names instead — "steps before STEP are
  satisfied from the attempts log where recorded" (#822). This version's
  log only ever records `prompt`/`call` in full, so it folds onto one of
  three behaviors: `call` through `verify` fold onto `--replay auto`;
  `read`/`plan`/`steer` fold onto a plain, unreplayed run (nothing before
  them is recorded at all); `prompt` is `--replay auto` with the #821
  system-prompt pin turned off, so a settings change the pin would
  otherwise absorb falls through to a live call instead. Whatever step it
  names, `--resume-from` also bypasses the manifest skip and the
  checkpoint store — naming a resume point is a deliberate ask to redo
  the document, and an unchanged-document skip would silently answer
  that ask with nothing at all. Mutually exclusive with `--replay` (a
  usage error, not a silent override); an unknown step name is also a
  usage error naming the closed vocabulary. `docs/extract.html`'s "The
  pipeline" section gains the step → behavior table.
- The `attempt` record gains `replayed_from` — the original `{run_id,
  attempt_seq}` a completion satisfied from `--replay` reused, absent on
  every live completion (ADR 0031 §3.2, #823). `scripts/extract_metrics.py`
  now skips any `attempt` record carrying it entirely (state, transport
  retries, elapsed seconds, tokens): the replay's own numbers describe
  the replay itself (near-zero time, the original's tokens restated),
  so counting it too would double the cost while zeroing out the time.
  `docs/extract.html` documents the field, three known limits of
  content-addressed matching (corrective-turn strict failures,
  ambiguous-pin fallback, and `rung` never gating a match), and
  `docs/long-running.html` cross-links `--resume-from` as the cheaper
  alternative to the manifest skip's all-or-nothing redo.
  **On-disk format change**: one additive field on the `attempt` record
  in `--out/.extract-trace/*.attempts.jsonl`, written only under
  `--replay`.

### Changed

- The `--structured-output auto` + no-endpoint usage error (#819) now names
  the recorded attempt's own `rung` field as the way to pin a rung
  explicitly instead of probing (#820). Wording only; still a usage error
  under the same conditions.

## [0.9.5] - 2026-08-25

An `extract` observability release (#784): a run now records enough to
find product problems after the fact — always on, beside the batches,
with the batch wire format untouched. Every written batch gets a trace
joining each item back to the text and the completion that produced it
(ADR 0023), every loss paired with the original text it was about (ADR
0024), the document's own paragraph coverage (ADR 0026), and what
taguru itself put into the prompt (ADR 0027); an attempts log keeps
every prompt and every answer in full, correction links, and the retry
machinery's own moves (ADR 0025 / 0028 / 0029). `taguru anchoring`
judges written batches against their own passage text, and
`scripts/extract_metrics.py` folds the records into per-document /
context / group / run metric tables; `docs/extract.html` gains the
reading guide — trace walkthrough, observation → knob table, and the
four axes (#794). No response-shape change; the new records are
additive sibling files and additive sidecar/checkpoint fields (older
checkpoints still load).

### Added

- `docs/extract.html` gains a reading guide for the records above
  (#794): a `jq` walkthrough from one batch line back to the piece,
  the full conversation, the correction chain, and the losses; an
  observation → knob tuning table (thresholds land after the #780
  baseline); and the four #784 questions each metric answers.

- `extract` writes a per-document **trace** beside every batch —
  `<out>/.extract-trace/<batch name>`, always on — joining every batch
  item (by its content key; the batch format is unchanged) to the piece
  of text and the completion that produced it: `document`, `chunk`,
  `piece` (`piece_id` = the checkpoint unit's sha256; `attempt` =
  `{run_id, attempt_seq}`, the Stage 2 corrective completion when one
  replaced the answer; `reused` for a checkpointed unit), and `item`
  records (ADR 0023, #785). The diagnostics sidecar now opens with a
  `kind: "run"` record and every `attempt` record carries `run_id`,
  `attempt_seq`, and `piece_id` (additive). Checkpoint units record the
  completion that produced them (`attempt`, defaulted on older files).
- The trace records every item the model's accepted answer held that
  the batch does not — mechanically removed (ADR 0013, Stage 1 and the
  Stage 2 alias prunes), dropped by `merge`'s contract, or folded as a
  duplicate — as a `loss` record with the item exactly as written, the
  rule, and **the original text** it was about (the cited paragraph,
  else the whole piece) (ADR 0024, #786). Removals are structured at
  the point of removal (`path`/`reason`/`item`; the report line,
  stderr, and the sidecar's `removed_items` strings are unchanged);
  checkpoint units store them so, and pre-0.9.5 checkpoints still
  load. Under `--lossy`, array elements that are not objects — dropped
  at parse — are recorded the same way.

- `extract` keeps every completion's **full prompt and full answer**
  beside the batch — `<out>/.extract-trace/<batch stem>.attempts.jsonl`,
  on by default (`TAGURU_EXTRACT_TRACE_ATTEMPTS=off` to disable): the
  system prompt once by hash, every other turn and the answer in full,
  the sidecar's ids and classification on each record; kept when a
  document fails, appended to on a checkpoint resume (ADR 0025, #788).
  The diagnostics sidecar and `TAGURU_EXTRACT_DIAGNOSTICS_RAW_BYTES`
  are unchanged.

- The trace records the document's own side of coverage: one
  `paragraph` record per canonical paragraph (`bytes`, `items`,
  `covered`, and the paragraph's text exactly when no kept item cites
  it) and, under `--coverage`, one `uncovered` record per gap with the
  full sentence — stderr's byte-capped quote is unchanged — the
  paragraph's text, and the owning chunk (ADR 0026, #787).

- The trace records the prompt's steering lists as data (ADR 0027,
  #789): one `steering` record per document, placed right after the
  `document` record, with `chunk_index: null` (document scope — every
  chunk sees the same lists; per-chunk context, when it arrives, adds
  records with the index set). Fields: `candidates` (ADR 0014's list
  as offered, capped at 100; `[]` when `--candidates` is off or the
  document yields none), `vocabulary` (`[{label, count}]` in prompt
  order — count desc then label asc, capped at 200, computed by the
  same code that renders the prompt block; `[]` when nothing has
  accumulated), `context_names` (`--vocabulary`'s prompted list,
  capped at 200; `[]` without the flag), and `schema`
  (`{types, constrained_relations}`, each capped at 200; `null`
  exactly when no schema block was prompted — no `--schema`,
  `mode: off`, or a schema with no types and no constrained
  relations).

- Corrective attempts name the attempt they correct: `attempt` records
  in the attempts log and the diagnostics sidecar gain `corrects`
  (`{run_id, attempt_seq}`, present exactly on corrective attempts —
  Stage 1: the same piece's previous attempt; Stage 2: the accepted
  attempt whose output is corrected; absent for a Stage 2 correction
  of a pre-0.9.5 checkpointed unit). The correction tuple — flagged
  issues → ask → answer → adoption, against the original text — and
  the correction success rate are joins over existing records (ADR
  0028, #790).

- The ladder's moves are records (ADR 0029, #791): the attempts log
  gains `kind: "move"` — `escalate` (`from_max_tokens`/`to_max_tokens`),
  `demote` (`from_rung`/`to_rung`), `split`
  (`piece_bytes`/`split_cap`/`sub_pieces`, the reason telling the
  output cap from a timeout) — each with `run_id`/`piece_id`/
  `chunk_index` and the stderr line's reason. Attempt records in the
  sidecar and the attempts log gain `transport_retries` (always
  present; the 429/5xx/transport tries folded into one attempt, now
  counted). stderr is unchanged.

- `scripts/extract_metrics.py` (#792): folds the trace and attempts-log
  records into metric tables — loss rates by item kind and reason,
  paragraph coverage (count- and byte-weighted), correction success,
  attempt-state and ladder-move counts, label concentration, graph
  shape, and time/token/money cost — per document, context (via a
  `--ledger` mapping), group, and run, as JSON and Markdown;
  `--compare` diffs two runs per document with improved/worsened
  counts. python3 standard library only.

- `taguru anchoring` (#793): judges extraction batches against their
  own passage text, offline — the anchoring rate (subject and object
  present in the cited paragraph, else the passage, as a
  `normalize_entry` substring match) in a **strict** (own spelling)
  and a **with-aliases** (alias group: the batch's own concept
  aliases plus `--vocabulary`'s context aliases) variant, the gap
  being the alias-dependent share, and **locator validity** (cited
  paragraphs that actually hold the subject or object). Needs only
  batch files, so it applies to pre-0.9.5 output unchanged; `--json`
  writes the report `scripts/extract_metrics.py --anchoring` folds
  into its tables.

### Changed

- `extract`'s stderr lists a document's mechanical removals per chunk
  in removal order, rather than the Stage 2 alias removals first
  (#786).

## [0.9.4] - 2026-08-23

An `extract` hardening release, driven by running the pipeline over
real Japanese corpora against a local model. The escalation ladder is
now finite and always reaches the split rung: the resend is capped at
`TAGURU_EXTRACT_ESCALATION_FACTOR` × the budget (ADR 0019, #761), a
timeout descends to the split rung instead of four same-size retries
(ADR 0020, #762), `--structured-output auto` demotes its rung at run
time when a chunk exhausts the ladder (ADR 0021, #760), and
`--chunk-bytes` exposes the per-call document size (ADR 0020). Output
quality fixes ride along: an alias an earlier document already settled
on, or one the corrective turn cannot fix, is removed with accounting
instead of breaking import or failing the source (#758; ADR 0022
/ #763), and single-character relation labels no longer snowball
through the reuse vocabulary (#759). Docs gain Japanese
embedding-model guidance (#764). No on-disk format or response-shape
change.

### Added

- `taguru extract --chunk-bytes N` / `TAGURU_EXTRACT_CHUNK_BYTES`
  (default 24576, at least 512): the document bytes per model call,
  previously a fixed 24 KiB. Lower it for a slow local provider or
  output-dense documents (statutes, minutes) whose answers outrun the
  time or token budget at the default cap. A manifest/checkpoint
  computation input when non-default, so existing manifests keep
  matching (ADR 0020, #762).

### Changed

- `taguru extract`: an association whose relation label is a single
  character (most often a bare Japanese particle picked up as the
  whole relation, e.g. `は`) is now removed mechanically, with the
  usual accounting — a single character functions as no relation at
  all (unusable for query/paths/schema), and because labels
  accumulate into the run's reuse vocabulary, a survivor got
  suggested back to every later chunk, snowballing into unrelated
  associations sharing one meaningless label (measured: 41/41
  associations in one Japanese document). A two-or-more-character
  label is unaffected — same anchor-nothing judgment `--candidates`
  already applies to single-character names. The "relation labels
  already in use" prompt block now also carries a reuse count
  (`label (×N)`) and ranks the most-reused label first, so a
  one-off label is no longer visually indistinguishable from an
  established one (#759).
- `taguru extract`: a cross-chunk alias issue (a spelling that shadows
  an association name, a mapping that conflicts with an earlier one)
  that the one Stage 2 corrective turn leaves standing is now removed
  with accounting — named on stderr, counted on the report line, in
  the diagnostics sidecar — instead of failing the whole source (ADR
  0022, supersedes ADR 0013 §3.3 for alias items only). An alias
  records a spelling variant, never a fact; failing the document over
  one uncorrectable alias cost every fact it held. A standing issue
  about an association (schema domain/range) still fails the source.
  A document that fails on a later chunk now says how many units are
  checkpointed and that a rerun without `--force` resumes from them
  (#763).
- `taguru extract --structured-output auto` now demotes its rung at
  run time (ADR 0021, supersedes ADR 0001 §6's once-per-run
  resolution for `auto` only): a probe-verified json_schema rung can
  still loop on a real document (15,000 tokens of schema-shaped
  output for a 2 KB abstract, measured), so when a chunk exhausts the
  ladder under a constrained rung — `length` at the budget and again
  at the escalated resend, or a timeout — the run drops one rung
  (json_schema → json_object → prompted JSON), reports it on stderr,
  and restarts that chunk at the ladder's top; only a chunk with
  nothing left to demote splits. Run-wide, never reversed, and only
  for `auto` — the pinned modes keep ADR 0001 §7's split (#760).
- `taguru extract`: under the escalation ladder (`--max-output-tokens`
  or `--structured-output`), a completion that runs
  `TAGURU_EXTRACT_TIMEOUT_SECS` out now descends to the split rung —
  the same next step as `finish_reason: length` — instead of being
  retried four times at the same size and then failing the source
  without ever splitting. A timeout is never escalated (a larger
  output cap cannot make a slow piece faster); at the split floor the
  source fails after one attempt with the timeout named and the two
  knobs that would have helped. Transport failures, 429 and 5xx keep
  their four attempts, and the legacy path (no controls engaged) is
  unchanged (ADR 0020, #762).

- `taguru extract`'s escalation rung is now capped (ADR 0019,
  supersedes ADR 0001 §7's "resend with no cap"): when an answer ends
  at `--max-output-tokens`, the one neutral resend is sent at
  `TAGURU_EXTRACT_ESCALATION_FACTOR` × the budget (default 2) instead
  of uncapped. A local model that loops under constrained decoding
  never ended the uncapped resend with `length` — it ran the
  `TAGURU_EXTRACT_TIMEOUT_SECS` timeout out, was retried as a
  transport failure, and failed the source without ever reaching the
  split rung (10–25 minutes per chunk measured). Capped, the loop
  ends with `length` and falls through to the split. `0` restores the
  uncapped resend. The factor is a manifest/checkpoint computation
  input only when non-default under a budget, so existing manifests
  keep matching; diagnostics' `requested_max_tokens` now shows the
  escalated cap on the resend attempt (#761).
- docs: `nomic-embed-text` is a poor pick for a Japanese corpus (a
  measured resolve inversion); the local RAG walkthrough and
  troubleshooting now point at a multilingual model
  (`embeddinggemma` over Ollama, or the in-process `local`
  provider's `multilingual-e5-small`/`-base`) instead, and explain
  why `taguru calibrate` can still report `OVERLAP` on a healthy
  multilingual model when concept-name glosses are only a few
  characters long (#764).

### Fixed

- `taguru extract` no longer writes an alias whose spelling an earlier
  document of the same run (or the `--vocabulary` context) already
  settled on as a different concept or label. Import refuses that
  rewire (`409 … already resolves to a different record`) and stops
  the stream with the earlier batches applied; the alias is now
  removed by the mechanical pass (ADR 0013) with the usual
  accounting — named on stderr, counted on the report line, in the
  diagnostics sidecar — and the consolidation audit proposes the
  merge later if the two spellings really are one entity. Names are
  claimed exactly where the label vocabulary accumulates: when a
  document lands and when a manifest-skipped document's batch is
  reread (#758).

## [0.9.3] - 2026-08-20

A hardening release: the codebase-wide audit series finished (#538
through #560), and every real bug it surfaced ships fixed here — the
router's single-instance divergences (#727), ingest deadline threading
(#728), the MCP bridge's tool-name refusal (#732), `taguru-code sync`'s
gitignore re-check (#733), benchmark's extraction-knob pinning (#734),
Bearer parsing per RFC 7235 (#731), both SDKs' packaging fixes
(#735/#740), extract's batch-name injectivity (#730), and the
export/remote/communities fixes (#751/#752). The
passages/hydrate/embedding consistency follow-ups (#709) and the
fastembed 6.0.0 upgrade (#710) round it out; the audits' test-gap
findings closed alongside, with the touched modules' mutation sweeps
back at zero missed (#708, #723/#724). One on-disk naming change:
`taguru extract`'s batch output files now carry a hash suffix (see
Fixed).

### Changed
- `taguru communities` and `taguru consolidation` share one
  `POST /import` chunk packer (`remote::pack_import_chunks`) instead
  of two near-identical private copies; consolidation's bodies now
  join batches with `"\n"` like communities' (was `"\n\n"` — the
  import parser skips blank lines, so the wire behavior is
  identical), and its `create` block now rides only the run's first
  batch, the communities pattern (`create` is consumed only when the
  artifact context does not exist yet, so repeating it on every batch
  was pure payload) (#752).
- `fastembed` updated to 6.0.0 (from 5.17.4); its only breaking change
  is an internal error-type refactor with no source-level impact here.
  `LOCAL_MODELS.download_mib` (and `taguru-code models`'s
  `download_mib` field) is re-measured against each model's actual
  cache-directory footprint — weights plus tokenizer/config, not just
  the ONNX file — and is slightly higher for all five models than
  before; `dims`/`license`/`e5_prefix`/`multilingual` are unchanged
  (#710).
- `passages.rs`'s snapshot decoder now `checked_add`s every wire-length
  offset before slicing, matching the discipline `embedding.rs::take`
  and `context::image`'s `Reader::take`/`checked_arena_str` already
  hold — no behavior change on 64-bit hosts, but a corrupted or
  hostile snapshot can no longer wrap `pos` around instead of being
  refused (#709).
- `PassageVectorStore::ensure_ann_index` no longer blocks a concurrent
  search through another thread's whole ANN build (0.6–1.3s at
  `PASSAGE_ANN_THRESHOLD`) with no visibility into its own deadline.
  The wait is now chopped into deadline-aware slices, and a search
  that runs out of budget while waiting falls back to the exact sweep
  for that call — the same substitute `top_matches` already takes
  when the deadline is too tight to build the index at all (#709).
  This is an internal behavior change; it does not change public
  declarations, wire formats, or response shapes.

### Fixed
- A full `taguru export` (no CONTEXT arguments, local or `--url`) now
  owns `--out`'s `*.jsonl` files: a stream left by an earlier export
  whose context or group no longer exists is removed (each removal
  reported on stdout), so importing the directory can no longer
  resurrect a deleted entity. Subset exports never prune, non-stream
  files are never touched, and a remote run that could not enumerate
  groups prunes nothing (#751).
- `taguru export --url`'s per-group fetch now validates the response
  through the same parser `taguru import` trusts — exactly one
  `taguru_group` record — instead of "parses as JSON", so an
  unexpected 200 body can no longer land as a `.group.jsonl` file
  reporting 0 members (#751).
- `export --url`, `compact --url` (both modes), and `consolidation
  --url` now refuse an unparseable or non-http(s) base URL upfront as
  a usage error (exit 2), the way `import --url` already did, instead
  of failing mid-run with exit 1 after printing their preamble (#751).
- `taguru extract`'s batch output names carry an unconditional hash
  suffix (`docs__aomine.md-<sha16>.jsonl`), the same injectivity fix
  checkpoint names received in #227: path flattening is not injective
  (`a/b`, `a:b`, and `a__b` all flatten to `a__b`), and while one
  run's collisions were caught, separate runs into the same `--out`
  silently overwrote each other's batch files (#730). Unchanged
  documents recorded under the old naming stay skippable (the skip
  path reads the manifest's recorded output name), and a changed
  document re-extracting under the new name removes its recorded old
  file so `taguru import DIR` never sees the pair as a duplicate
  source.
- `taguru extract`'s fabrication diagnostic names BOTH positions when
  an association's subject and object are each absent from the
  document, instead of only whichever field was checked first (#730).
- Bearer credentials parse per RFC 7235's `auth-scheme 1*SP token68`:
  one or MORE spaces between `Bearer` and the token authenticate
  alike (strictly one space used to be required); no separator at all
  is still refused (#731).
- `taguru-mcp`'s refusal for a tool call whose `params.name` is
  missing, empty, or not a string now says "tool name is required"
  instead of the baffling `unknown tool ''` (#732).
- `taguru-code sync` re-checks every incremental candidate against the
  current universe (`git ls-files --cached --others
  --exclude-standard`) before importing (ADR 0010 §3, issue #733): a
  file newly gitignored — `git rm --cached` plus a staged
  `.gitignore`, nothing committed — still exists on disk and used to
  re-import (the path secrets would leak in by). A candidate outside
  the universe now retracts instead, sweeping out whatever an earlier
  sync had imported for it.
- `taguru benchmark` pins the remaining five `TAGURU_EXTRACT_*` knobs
  explicitly per cell (ADR 0003 §5, issue #734):
  `CORRECTIVE_CONTEXT_BYTES`, `COVERAGE`, `DIAGNOSTICS`,
  `DIAGNOSTICS_RAW_BYTES`, and `SCHEMA` are now set (at extract's own
  defaults) after the namespace scrub and recorded in
  `manifest.json`'s `extraction_settings`. The two numeric knobs read
  `""` as unset now, matching the path-valued keys, so "explicitly the
  default" has a spelling.
- `taguru benchmark compare` warns when one model's runs resolved
  DIFFERENT structured-output rungs (`structured_output_resolved` in
  the manifest) — the ADR 0003 §6 safety mechanism that had a writer
  but no reader; mixed-rung aggregates are called out instead of
  passing silently (#734).
- `taguru router` closes four divergences from a single instance
  (#727): `GET /groups`/`GET /contexts` floor an explicit `limit=0` to
  one row (`clamp_page`), matching the shard's own keyset-page
  contract so SDK iterators never read a sized-zero page as
  end-of-collection; `POST /maintenance/compact` answers 502
  `shard_unreachable` when NO shard could be asked, like `/flush`,
  instead of an empty 200 sweep report; a group PATCH's
  `remove_contexts` members are no longer existence-checked (a single
  instance treats removals as an idempotent set difference); and a
  group import outcome is labeled from the union's view — an empty
  created projection beside unchanged siblings answers `unchanged`,
  never a false `replaced`. Import refusal rewraps also count landed
  batches/schemas from each request's own ranges (a shard success with
  an unreadable envelope still landed), and `TAGURU_ROUTE_MAP` refuses
  a host-less shard URL (`http://`) at parse time with its line
  number.
- `apply_batch` (the shared write path behind `POST /import`, `POST
  /contexts/{name}/promote`, `taguru import`, and `taguru-code sync`)
  now threads its caller's deadline into the association writes
  instead of writing under `Deadline::unbounded()` between the HTTP
  loop's own checkpoints — a spent budget refuses inside the batch
  (`deadline_exceeded`; the import marker stays and the retry is
  exact). The offline CLI entrances keep their unbounded runs (#728).
- `taguru import --url`'s mid-stream refusal diagnostics now count
  unsent GROUP records beside the existing batch and schema tallies
  (#728).
- TypeScript SDK: `require("taguru/testing")` no longer crashes at
  load — the CJS bundle derived its module directory from
  `import.meta.dirname`, which tsup's esbuild leaves empty in CJS
  output, so `REPO_ROOT` initialized from `resolve(undefined, ...)`.
  The directory now comes from `import.meta.url` in the ESM output
  and `__dirname` in the CJS one, and a new `check:cjs` step in the
  SDK CI executes both CJS bundles under `require()` so this class of
  break cannot ship silently again (#740).
- Python SDK: `_models.py`'s `__all__` names all 102 defined model
  classes (39 were missing); a new AST-based unit test keeps the list
  and the definitions from drifting again. No runtime change —
  `taguru`'s public re-exports were already complete (#735).
- Hydration's published-file fetcher (`fetch_published_if_stale`) now
  sends only `InvalidData`/`NotFound` errors through the manifest
  re-read arbiter, matching the log-lane fetcher's existing
  selection. A permanent failure (a permission error, or anything
  else `ship::fetch` collapses to `io::ErrorKind::Other`) used to
  burn all `FETCH_REFRESH_ROUNDS` re-reads (~600ms) before surfacing;
  it now fails on the first attempt (#709). This does not change
  public declarations, wire formats, or response shapes.

## [0.9.2] - 2026-08-17

An observability release: the #549 audit of the metrics/tracing layer
and everything it surfaced, plus the cross-search span asymmetry #690
had flagged since v0.9.1. No wire format or API response shape
changes; the Prometheus exposition is byte-identical (the breaker
families' renderer was deduplicated, not reworded). Alongside the
fixes, the audit's measured test gaps closed (issue #699): the
assemble-evidence tree, the search lanes' cross-thread span hand-off,
and the stdio bridge's `taguru.tool_call` span are now verified
against a real OTLP collector, and the embedding/hydrate/passages
modules got their own audited mutation sweep (issue #550, findings
tracked in #708–#710).

### Added
- Cross-context passage search (`POST /sources/search`) now traces:
  one `taguru.passage_search` span per request (`taguru.context.count`
  marks the fan-out width, cache outcomes recorded exactly as the
  single-context span does) with one `taguru.passage_search.target`
  child per target — which also re-parents each target's BM25/ANN/fuse
  lane spans into the request's trace; previously they exported as
  parentless traces of their own (issue #690).
- The router's transparent per-context proxy routes
  (`/contexts/{name}`, `/contexts/{name}/{*rest}`) now dispatch under
  the same `taguru.shard_call` client span the fan-out verbs use, and
  inject the router's own span into the forwarded trace headers — the
  one hop where a trace still stopped dead at a process boundary.
  Response bytes stay untouched, and with OTLP export off the
  pass-through is bit-identical to before (issue #696).
- ADR 0008's registered-but-unimplemented vocabulary now ships (issue
  #697): `taguru.rerank.outcome` (the `taguru.rerank` span moved into
  the §12 decision driver, so pre-flight refusals and the permutation
  verdict reach traces too), `taguru.search.floor` (the effective
  cosine floor, on the single and per-target search spans),
  the `deadline_exceeded_before_start` skip event on the remote-MCP
  pre-flight refusal, and the communities lane's `taguru.op`/
  hit-count attributes plus a stable `no_communities_artifact` skip
  reason. `taguru.resolve.tier` is documented as deliberately
  metrics-only (a per-cue verdict has no per-cue span to ride).

### Changed
- Every `taguru.*` count/index/bytes span attribute now exports as a
  real OTLP intValue (issue #697): the code recorded raw `usize`/`u64`,
  which this tracing stack serializes as text — backends could neither
  aggregate nor compare any count. 66 sites swept to explicit `i64`.
- `taguru.search.ann`'s `taguru.search.pool` records the EFFECTIVE
  pool cap (clamped to the row count) instead of the raw request —
  explain's unbounded sweep passes `usize::MAX`, which previously
  wrapped to `-1` on the wire.
- With OTLP export enabled, the proxy hop rewrites `traceparent` to
  the router's own span (see Added); a deployment that relied on the
  bare pass-through of the caller's header will now see the router's
  hop in its traces — which is the fix, but worth knowing when
  comparing traces across the upgrade.

### Fixed
- The flaky `tracing_router` shutdown hang (issue #693): the test
  harness's `stop_gracefully` now escalates — 30s grace, a second
  SIGTERM, then SIGKILL with bounded reaping — and self-diagnoses
  which shutdown stage wedged, so a recurrence names its cause
  instead of timing out the whole suite.
- `Histogram::observe` computed `elapsed.as_micros()` twice per
  observation; the metrics module doc no longer claims a cheaper
  hot path than the per-route counters actually have (issue #700).
- docs/tracing.html and sdk/spec/tracing.yaml realigned with the
  shipped vocabulary (issue #698): the never-existent
  `taguru.mcp.retrieve` span name corrected to `taguru.retrieve`, the
  assemble-evidence tree described as it actually nests (no
  `describe`, `taguru.passages` as a first-class lane, opt-in
  `taguru.communities`), `taguru.embed` placed as
  `taguru.passage_search`'s direct child (not under the ANN span), and
  the reason/attribute tables completed (`bridge_unreachable`,
  `taguru.fallback.reason`'s four values, `schema_load_failed`/
  `schema_write_failed`, the count-attribute family).

## [0.9.1] - 2026-08-16

### Added
- Python/TypeScript SDKs: `promote`/`analyze_communities`/`embeddings_status`
  — the last three HTTP endpoints with no client-side coverage
  (`POST /contexts/{name}/promote`, `GET /contexts/{name}/communities`,
  `GET /contexts/{name}/embeddings`), all three already documented in
  `src/llm-protocol.md` but missing from `sdk/spec/surface.yaml` and
  both SDKs (issue #625).
- `/metrics` gains four series: `taguru_embed_slot_waiters`,
  `taguru_embed_slot_waits_total`, and `taguru_embed_slot_timeouts_total`
  expose contention on the embed concurrency slots (issue #563), and
  `taguru_replication_permanent_errors_total` counts shipper/tailer
  errors classified as permanent deployment problems
  (`PermissionDenied`/`Unauthenticated`/`NotSupported`/
  `UnknownConfigurationKey` — escalated to `taguru::audit` instead of
  being retried forever as if they were network blips) (issue #616).
- Compaction outcomes say whether the rebuilt image actually landed
  on disk: `CompactOutcome` gains `image_persisted: bool` and
  maintenance-compaction reports gain `skipped` (a context whose entry
  failed to load surfaces as a skip, not silence). Both additive with
  serde defaults, so payloads written before the upgrade still parse
  (issue #586).
- `sources/search/explain` responses gain `limit_to_reach_reason`
  (omitted unless set): `"unreachable"` distinguishes "no limit would
  surface this paragraph" from a merely absent `limit_to_reach`
  (issue #601).

### Changed
- `ApiError` gains an additive `issues_total: usize` field (present only
  when nonzero) — the failure-side counterpart to
  `ApiResponse.schema_violations`: `issues`' true count surviving
  `validation_error`'s own `MAX_LISTED_ISSUES` truncation, machine
  readable rather than only ever parseable out of the refusal's prose
  ("N issues total; showing the first 20"), which stays as-is alongside
  it (issue #623). The same series also tightens the error surface: the
  source-filter tag-count refusal now answers `over_limit` instead of
  `invalid_argument`; `POST /contexts/{name}/schema/audit` rejects
  unknown body fields with `400 malformed_request` instead of silently
  ignoring them; the keyset listings' `prefix`/`after` cursor strings
  are capped at 1032 bytes (previously unbounded, the one request
  string that never reached a length gate); and a capacity-exceeded
  race deep inside `/import`/`/promote` apply streams now answers with
  the structured `stream_refusal` shape instead of a bare access
  message.
- `taguru restore`'s exit codes now follow the documented house rule
  end to end: a malformed URL, unrecognized scheme, or bad flag exits
  2 (usage), while a store that parsed fine but refused to open — bad
  or missing credentials, a rejected cloud config, an unusable local
  path — exits 1 (bucket unusable) alongside "no fence, no complete
  generation". A failed restore also cleans up what it already wrote
  under `--out`, so a retry no longer needs the operator to empty the
  directory by hand (issue #616).
- `taguru restore` refuses a generation whose `complete` marker
  predates the manifest format instead of attempting the legacy
  segment-listing restore, which has been removed (issues #618/#619).

### Fixed
- `DELETE /contexts/{name}` racing a rename of the same context now
  returns `409 conflict` ("mid-rename; retry after it completes")
  instead of `500`, and no longer writes a "context deleted" audit
  line for a delete that did not happen (issue #561).
- `limit=0` on the paged listings — the context directory,
  source/alias/group/coverage listings, and
  `GET /contexts/{name}/changes` — now returns one item instead of an
  empty page, so `0` no longer reads as EOF to a cursor loop
  (issues #585, #676).
- `sources/search/explain` contract repairs: early-return refusals now
  still carry the `filter` report (previously always absent on those
  paths), and `score`'s scale switch and `cutoff_score` both derive
  from whether the vector lane actually ran — explain can no longer
  claim a fused scale for a search that scored lexical-only
  (issue #601).

## [0.9.0] - 2026-08-09

### Added
- docs: `taguru-code` now has its own reference page
  (docs/taguru-code.html) — the full verb surface
  (`sync`/`watch`/`find`/`tree`/`status`/`evalset`/`eval`/`models`
  with every flag and default), the ripgrep-equivalent universe, the
  `.taguru` data directory, ranked lookup without aliases, the
  accuracy gate, and the `TAGURU_USAGE_LOG*` knobs. Previously only
  `taguru-code models` appeared anywhere outside `--help`.
- `taguru router` hot-reloads `TAGURU_ROUTE_MAP` (#515): SIGHUP swaps
  the map at runtime (unix; an unreadable file logs a warning and the
  map already serving stays in effect) and a content-digest file
  watch picks up edits with no signal at all — keyring-style, no
  restart. In-flight requests keep the one map snapshot they started
  with, so a swap never mixes two maps inside one fan-out.
- `POST /contexts/{name}/promote` and the `promote` MCP tool (#466
  S2, ADR 0018): graph-path memory promotion — the named scratch
  sources move into an established destination context as the
  export/import round trip in one call, no LLM anywhere in the path.
  Each source moves whole (passage, `date`, tags, only its own share
  of every edge's weight; aliases exactly when their canonical is
  live in the promoted slice, the rest counted in `aliases_dropped`),
  source ids survive so promoted citations still name the session,
  and applying is per-source retract-then-apply — re-promotion is
  idempotent. The destination is never created and its own schema
  judges the incoming batches; a missing source id refuses the whole
  request path-addressed. After a real apply the destination's
  consolidation audit (all three checks, default ceilings) rides back
  under `audit` — candidates to judge, never applied — and
  `?dry_run=true` previews the same `batches` shape with nothing
  written. Write role, `retract_source`'s classification; the
  destination named in the body is scope-checked like `/import`'s
  body contexts.

- `taguru extract --source-id ID`, `--date WHEN`, `--tag TAG` (#466
  S1, ADR 0017): bake the promotion runbook's source conventions into
  the written batch — the `session:{agent}:{id}` header source (with
  the `/{doc}` stem suffix across several documents, collisions
  refused), and the passage line's `date` (`YYYY-MM-DD` or epoch
  seconds) and `tags`. All three are manifest computation inputs
  (`serde(default)` — older manifests keep matching default runs) but
  deliberately not checkpoint inputs: a metadata change rewrites the
  batch while reusing every cached chunk answer. `--date`/`--tag` with
  `--no-passage` is a usage error (metadata rides the passage line).
- `taguru extract --coverage` / `TAGURU_EXTRACT_COVERAGE` (#496 S4,
  ADR 0016): report every sentence that holds a candidate pair (two or
  more deterministically segmented document names) yet is covered by
  no extracted association — the systematic recall ceiling made
  visible, per document, with each sentence quoted on stderr and
  counted on the report line and in the diagnostics `document` record
  (additive `uncovered` field). Report-only and off by default: the
  batch is unchanged, the flag is not a computation input, and a
  manifest-skipped document is judged from its already-written batch
  with no model call.
- `taguru extract --vocabulary PATH` / `TAGURU_EXTRACT_VOCABULARY`
  (#496 S3, ADR 0015): steer a new document's spellings toward a
  target context's existing vocabulary, loaded from exported batch
  streams (file or directory). Concept names and labels are offered as
  preferred spellings (alias spellings never — they are the twins a
  canonical folds), harvested labels seed the relation-label block
  from the first document, and a context spelling is admitted by the
  mechanical occurrence check. Off by default; the harvested name
  set's content digest is a manifest/checkpoint computation input
  (`serde(default)`, so older manifests keep matching default runs).
  `taguru benchmark extract` forwards `--vocabulary` and records
  `extraction_settings.vocabulary_sha256` (additive, default `""`).
- `taguru extract --candidates` / `TAGURU_EXTRACT_CANDIDATES` (#496 S2,
  ADR 0014): offer the document's own names — segmented
  deterministically, dictionary-free — to the model as preferred
  subject/object spellings, preventing spelling twins at answer time
  instead of detecting them at audit time. Non-restrictive by contract
  and off by default; the control is a manifest/checkpoint computation
  input, so toggling it re-extracts. `taguru benchmark extract` gains
  the matching `--candidates` forwarding, and its `manifest.json`
  `extraction_settings` records two new fields — `candidates` and
  `lossy` (the latter closes a pre-existing resume-fairness gap):
  both additive with `serde(default)` (`false`), so existing results
  directories keep loading and match default-off/non-lossy reruns.
- Mutation testing for the core Python SDK: `mutmut` seeds faults and the
  new `sdk/spec/check_mutants.py` gate (a `python-mutation` CI job, run on
  the latest Python) fails on any surviving mutant not on the reviewed
  `sdk/python/mutation-baseline.txt` allowlist. `sdk/python-langchain`
  carries a `[tool.mutmut]` config for manual runs but is not gated (its
  coverage leans on the server-backed integration suite).
- Mutation testing for the core TypeScript SDK, the Stryker twin of the
  gate above: `npm run test:mutation` (sdk/typescript) seeds faults via
  Stryker against the hermetic unit suite, and the new
  `sdk/spec/check_mutants_ts.mjs` gate (a `typescript-mutation` CI job)
  fails on any escaped mutant not on the reviewed
  `sdk/typescript/mutation-baseline.txt` allowlist. `client.ts`/
  `testing.ts` lean on the server-backed integration suite (as
  `sdk/python`'s `_async`/`_sync` do), and `sdk/typescript-langchain` is
  not gated, mirroring `sdk/python-langchain`.

### Fixed
- `taguru-code <verb> --help` (and `-h`) now answers the usage and
  exits 0 for every verb — it used to fall into each verb's own
  parser as `unknown flag '--help'` (exit 2), and `watch --help`
  would have looped instead of answering. The usage text also now
  names every flag the verbs accept: the shared
  `--context`/`--data-dir`, plus `find --limit`, `evalset --sample`,
  and `eval --thresholds` were all undocumented in `--help`.
- Full-code audit, first pass (#520): `POST /import`'s group-restore
  timeout refusal now carries `integrity`/`durable_batches`
  machine-readably, like the batch loop's own timeout always did
  (additive response-shape change; a resuming importer no longer has
  to parse the durable count out of the message on this one arm), and
  a golden wire fixture now pins the `/import` refusal envelope.
  `promote` refuses over 1,000 `sources` with `over_limit` like every
  other list-shaped input — previously the one uncapped list, buying
  per-id validation work proportional to attacker-chosen size.
- Also #520: the embeddings reads (`GET /contexts/{name}/embeddings`,
  semantic twins/resolve/explain) now hold the entry's tombstone
  fence over their sidecar loads — racing a `DELETE` answers the same
  404 the context endpoint gives, never a 200 assembled from unlinked
  (or a successor generation's) sidecar files. Smaller: `benchmark
  compare` drops end-before-start wall-clock samples and lets a
  re-processed document's LAST `end` record supersede the first;
  evalset `case_id` emptiness is trimmed like every other field's;
  the passage ANN index no longer has a latent empty-store panic; a
  replica lane's behind-age clears on a shipped seq at or below the
  applied one.
- Full-code audit, second pass (#522): the consolidation audit's
  `contradiction.objects[].sources` no longer lists a source whose
  own accumulated sum cancelled to exactly zero (the posture
  `contested` already took) — **behavior change**: evidence rows and
  the fingerprints built over them move for groups that carried such
  a source; standing judgments on those fingerprints re-judge once.
  `checks` gains the shared 1,000-item `over_limit` cap.
- Also #522, replica correctness: a tailed context's in-memory meta
  (pinned, description, revision bookkeeping) can no longer freeze
  indefinitely when a per-request load wins the hydration race
  against a failed tailer poll — the tailer now carries the refresh
  debt across polls (recorded before the shared pass can fail) and
  pays it on the next poll. `replica_refresh` also re-stats
  `taguru_wal_bytes`/`taguru_passages_wal_bytes` (tailed copies never
  pass through the writer's live byte accounting; a cold unpinned
  context understated both indefinitely), zeroing only on `NotFound`.
  The pre-v5 image migration compares its two summation orders under
  a first-order rounding bound instead of exact f64 equality, so
  regrouping noise no longer credits a phantom attribution that
  `retract_source` can never remove. `taguru extract --source-id`
  refuses whitespace-only ids like `--tag`; `search_passages`/
  `explain_search` declare `minimum: 0` on `since`/`until` like their
  sibling tools.
- `POST /import?dry_run=true` now seeds each batch's checks with what
  the batches before it would intern and create, so two spurious
  mid-stream refusals the real import never raises are gone: an
  `UnknownCanonical` alias rejection when a stream's aliases trail
  their canonicals (every export — aliases ride the last batch), and
  a `no_context` refusal on every post-first batch of a restore into
  a fresh context name (the create block rides only the first batch).
  Cross-batch alias conflicts remain un-predicted — that direction
  only lets a preview pass what the real run would refuse, like the
  capacity caps the preview contract already documents as advisory.
- TypeScript SDK: ported the Python SDK hardening that had not reached
  the TypeScript twin — `contexts.delete`/`groups.delete` no longer
  auto-retry after an ambiguous transport failure (the retry turned an
  applied delete's success into `NotFoundError`), and
  `exportStream`/`exportToFile` now raise the SDK's `TransportError` on
  a failed connect or a mid-stream connection drop like every other
  call path.
- TypeScript LangChain: ported the Python LangChain hardening that had
  not reached the TypeScript twins. `DocxConnector`/`PptxConnector`'s
  decompression-bomb guard now measures the real decompressed size by
  bounded streaming inflation (shared `unzipWithinCap` in structure.ts)
  instead of trusting the zip's forgeable declared entry sizes.
  `HtmlConnector` detects UTF-16 (BOM'd or BOM-less) instead of reading
  it as UTF-8, refuses decoded text carrying NUL characters as
  `corrupt`, reports post-redirect failures under the final URL, and no
  longer flags a hidden `iframe` as `partial_extraction`. Only
  control-character-free vocabulary labels are folded into the
  extraction prompt (second-order prompt-injection path via planted
  labels). Single-context retrieval isolates the graph/text lanes like
  the cross-context path, and the graph lane fetches citations
  concurrently. `FilesystemCheckpointStore` holds an advisory
  per-source lock (PID-stamped lock file with dead-holder reclaim —
  Node has no stdlib `flock`) so concurrent runs stop clobbering each
  other's checkpoints, and the ingester proceeds without checkpointing
  on contention. `FileObjectStore.list()` skips an unreadable
  subdirectory instead of aborting the whole scan (an unreadable root
  still surfaces). Presigned-URL canonicalization also strips
  `X-Amz-Date`/`X-Amz-Expires`/`X-Amz-Algorithm`/`X-Amz-SignedHeaders`
  and their `X-Goog-*` equivalents. `PdfConnector` offers
  extraction-raising pages to a configured `OcrAdapter`, and
  `DocxConnector` with `extractHeadings: false` no longer derives
  `metadata.title` from a heading.
- Python and TypeScript LangChain: single-context retrieval with only
  ONE lane enabled now raises when that lane fails, instead of returning
  an empty result that reads as "nothing found" — completing the
  lane-isolation fix (which only covered the both-lanes-enabled case).
- Python LangChain: `HtmlConnector` now detects BOM-less UTF-16 (and
  refuses any text that still decodes with stray NUL bytes) instead of
  reading it as UTF-8 — a page that decoded without error but left
  `<script>` bodies in the extracted text now decodes correctly or is
  reported `corrupt`. A fetch that fails *after* a redirect
  (`>= 400` status or a non-HTML content type) now reports the final
  URL as the source id, matching the success path. `DocxConnector`/
  `PptxConnector`'s decompression-bomb guard now measures the real
  decompressed size by (bounded) decompression instead of trusting the
  zip's `file_size` header, which an attacker can forge small.
  `FileObjectStore.list()` skips an unreadable subdirectory instead of
  aborting the whole enumeration (a permission denial on the store root
  still surfaces). `TaguruRetriever`'s async graph lane cancels its
  still-in-flight citation fetches when one raises, and its
  cross-context walk no longer swallows a `CancelledError` returned by
  `asyncio.gather`. `FilesystemCheckpointStore`'s advisory lock is now
  fork-safe: a forked child re-acquires rather than trusting an
  inherited lock entry, so it correctly conflicts on a source the
  parent holds.
- Python SDK: `decode()` now refuses a wrong-shaped container inside a
  response (a `list` field fed a dict, a `dict` field fed a list) with
  `ResponseShapeError`, instead of silently taking a dict's keys or
  escaping as a bare `AttributeError` past `except TaguruError`.
  `contexts.delete`/`groups.delete` no longer auto-retry after an
  ambiguous transport failure — a repeat of an applied delete answers
  404, so the retry turned success into `NotFoundError`.
  `export_stream`/`export_to_file` now raise the SDK's
  `TransportError` on connection failures like every other call path.
  `backoff_delay` no longer overflows at extreme retry counts.
- Python LangChain: `PdfConnector` now offers pages whose text
  extraction *raised* to a configured `OcrAdapter` (previously only
  sparse-but-successful pages were recovered). `DocxConnector` with
  `extract_headings=False` no longer derives `metadata.title` from a
  heading. Presigned-URL canonicalization also strips
  `X-Amz-Date`/`X-Amz-Expires`/`X-Amz-Algorithm`/`X-Amz-SignedHeaders`
  and their `X-Goog-*` equivalents, so the same object presigned twice
  keeps one source id. `TaguruRetriever` with a single `context=` now
  isolates the graph and text lanes like the multi-context path
  already did (one lane failing no longer discards the other's hits),
  and the async graph lane fetches citations concurrently.

### Changed
- SDK client tracing (Python and TypeScript): the aggregate
  citation-miss telemetry is now the same event shape the server
  emits — one `taguru.skip` event with
  `taguru.reason=citation_passage_missing` and the count in
  `taguru.citation.missing`, on the `taguru.citations` phase span —
  instead of the SDK-only `taguru.citation_missing` event name
  (**telemetry shape change**: a dashboard or alert filtering on the
  old event name needs the new filter; one query now reads both
  producers). `citation_passage_missing` joins the shared skip-reason
  vocabulary in `sdk/spec/tracing.yaml`.
- Python LangChain ingest checkpoints are now written as JSON Lines
  and appended per chunk (**on-disk format change**; files from older
  versions still load, and a torn trailing line from a crash is
  discarded on resume). Saving is O(chunk) instead of rewriting the
  whole accumulated state each chunk. `FilesystemCheckpointStore`
  additionally holds an advisory per-source lock so two runs over the
  same source no longer clobber each other's progress — the loser
  proceeds without checkpointing and says so in a `RuntimeWarning`.
  `DocxConnector`/`PptxConnector` gain `max_decompressed_bytes`
  (default 8× `max_file_bytes`): a zip whose declared uncompressed
  size exceeds it is refused as `content_too_large` before parsing,
  closing a decompression-bomb hole the compressed-size cap left open.
  `TaguruIngester` folds only control-character-free labels from the
  context's vocabulary into its extraction prompt, cutting off a
  second-order prompt-injection path via planted labels, and now
  validates `chunk_bytes`/`vocabulary_cap` at construction.
- `taguru extract`'s strict (default) mode now removes mechanically —
  before spending any LLM corrective turn — items that could never
  import as answered: associations/aliases with a required field
  missing or empty, self-referential aliases, aliases whose canonical
  resolves to nothing, and subjects/objects that never appear in the
  document text (#496 S1, ADR 0013). The corrective turn is demoted to
  the last resort for what removal cannot judge (wrong-typed or
  out-of-range values, shadowing/conflicting aliases, schema
  violations). **Behavior change**: a source that previously failed
  after fruitless corrective turns on such items now succeeds with the
  removals named on stderr, counted on the report line as
  `removed (mechanical validation)`, and listed in the
  `--diagnostics-out` sidecar (`attempt` records gain `removed_items`,
  `document` records gain `removed` — both additive). `--lossy` is
  unchanged byte for byte. Extraction checkpoint files gain a
  `removed` field per unit (`serde(default)`; older files still load).

## [0.8.0] - 2026-08-05

### Added
- The document-erasure lifecycle is now complete (#437). `POST
  /contexts/{name}/sources/retract?dry_run=true` previews the same
  `{associations_touched, passage_removed}` the real call reports,
  with nothing written — no WAL op, no import marker, no audit line —
  exposing the exact read-only footprint check `/import?dry_run=true`
  already ran internally. And `POST /contexts/{name}/compact` (the
  maintenance sweep included) now also rewrites the passage log
  without retracted sources' text: previously the graph image dropped
  its dead records but a withdrawn passage's bytes lingered behind a
  tombstone until the log's own size-triggered compaction happened to
  run, so "retract, then compact" did not yet mean "erased." The
  compact response gains `passages_compacted` (additive,
  `#[serde(default)]` so `compact --url` reads older servers). The
  runbook — retraction withdraws truth, compaction removes bytes, both
  are needed for a deletion request, names survive, replicas compact
  separately — is documented in troubleshooting and the `/protocol`
  manual. `dry_run` rides the `retract_source` MCP tool and both SDKs
  (`sdk/spec/surface.yaml`).
- `GET /contexts/{name}/changes` (#422) — the polling change feed: one
  page of content-change events after an opaque cursor, so a client
  cache, an external index, or a recomputation trigger can ask "what
  changed since I looked" instead of re-listing everything. Events
  aggregate per write call, never per line (`associations_added{count}`,
  `association_retracted`, `aliases_added`/`removed`,
  `source_stored`/`source_retracted`, `schema_updated`), emitted
  inside the same lock that advances the revision counters so the two
  can never disagree, across every entrance — HTTP, MCP, and `/import`
  alike. Omitting `since` starts tailing (an empty page whose `next`
  is the position to poll from, the bootstrap after a full sync);
  `more: true` says events past `limit` are already waiting. The feed
  is a bounded in-memory ring per context, deliberately not persisted
  history — the per-context WAL truncates on every image flush, so
  there is nothing durable to serve — and a lost position (restart,
  delete-and-recreate, or falling further behind than the ring
  retains) answers the new 410 `stale_cursor` (additive to the error
  vocabulary) rather than a silently incomplete page: full resync,
  then tail again. Cursors are opaque and node-local. Exposed as the
  `changes` MCP tool and in both core SDKs (`changes`/`changes()`,
  `sdk/spec/surface.yaml`), pinned as wire-contract fixtures, and
  documented in the `/protocol` manual.
- `langchain-taguru` grows GCS and Azure Blob object-storage backends
  (#414, the connectors ADR 0007 §13 deferred): `GCSObjectStore` (the
  `gcs` extra) and `AzureBlobObjectStore` (the `azure` extra) implement
  the same `ObjectStore` protocol `S3ObjectStore` does, so
  `sync_object_storage` ingests a GCS bucket or an Azure container with
  the identical dispatch, two-layer checkpoint, and deletion policy —
  and `open_object_store` now speaks the exact scheme set the server's
  own replication path (`src/ship.rs`) does: `s3://`, `gs://`, `az://`,
  `file://`. Each backend reads only its cloud's standard credential
  chain (ADC, `DefaultAzureCredential`) with no parameter that could
  carry a key or SAS token, and classifies failures into the same
  transient/permanent split ADR 0007 §9 fixed for S3. GCS maps its
  always-present `generation` onto the checkpoint's strongest
  fingerprint tier (not gated on bucket versioning the way S3's
  `VersionId` is) and stands custom metadata in for object tags;
  Azure's blob index tags map onto object tags directly, with the same
  tags-only permission degrade.
- `watch_directory` (#414, the third and last connector ADR 0007 §13
  deferred): the continuous form of the local-tree sync — one
  `sync_object_storage` pass over a `file://` directory per poll,
  yielded as a `RunReport` from a generator the caller owns, with a
  cooperative `should_stop` honored before, during, and between
  passes. Polling over the existing two-layer checkpoint by design
  (an unchanged file is skipped on its `(size, mtime)` listing
  fingerprint without being opened), rather than a platform
  filesystem-event API that would add this package's first non-parser
  runtime dependency and still miss events on network and bind
  mounts. Stdlib-only; deletion stays report-only by default.
- `POST /contexts/{name}/paths` (#418) — the 手繰り between two
  concepts: every simple path from an origin to a target, shortest
  first, each trail carrying the whole concept `path` plus its
  associations in walk order with full attributions. `activate`
  spreads outward and `explore` sweeps a neighborhood; neither could
  answer "how are these two related?" without the client re-walking
  the graph by hand. Traversal follows `explore`'s exact discipline —
  bidirectional, labels never bridge, retracted edges never bridge,
  ADR 0009 §6.3's `schema:type` exclusion applies once a schema
  document exists — and ranking is deterministic: distance ascending,
  then weakest-link strength descending (the smallest raw cumulative
  |sum| along the trail — corroboration outranks a single emphatic
  assertion, the same discipline `activate` ranks by), then insertion
  order. Simple-path enumeration is combinatorial in the worst case,
  so one call examines at most a fixed edge budget and reports
  `capped: true` when it bites — `total` is then a lower bound, never
  a silently complete-looking count. `max_depth` shares explore's
  ceiling (10); `limit` defaults to 10, capped at 100 (each trail is a
  whole chain of associations, so pages weigh more than single-match
  endpoints). Exposed as the `paths` MCP tool, in both core SDKs
  (`paths`/`paths()`, `sdk/spec/surface.yaml` like every other
  cross-language method), pinned as a wire-contract fixture
  (additive: `HTTP_CONTRACT` unchanged), counted on `/metrics` as
  `taguru_searches_total{op="paths"}`, and documented in the
  `/protocol` manual's endpoint table and retrieval discipline.

## [0.7.0] - 2026-08-05

### Added
- Both core SDKs gain the rest of the schema surface:
  `put_schema`/`putSchema`, `audit_schema`/`auditSchema`, and
  `validate_schema`/`validateSchema`, alongside the existing
  `get_schema`/`getSchema` — closing the parity gap with HTTP and MCP,
  which already exposed all four; an SDK-only integration previously
  had to drop to raw HTTP to install, audit, or dry-run a schema.
  `audit`/`validate` decode the shared `SchemaAudit` shape
  (`{total, violations: [{association, issues}], untyped_concepts,
  undeclared_types, unknown_labels, reserved_alias_conflicts}`,
  ADR 0009 §10) with `violations` paging like every other match list;
  Python's `put_schema`/`validate_schema` accept either a plain mapping
  or the decoded `SchemaDocument` dataclass. Recorded in
  `sdk/spec/surface.yaml` like every other cross-language method.
- `POST /contexts/{name}/unreachable_from` joins ADR 0009 §6.3's
  traversal exclusion, amending #381's three-exclusion list: once a
  schema document is installed, `schema:type` edges are invisible to
  the coverage audit — never a bridge in the reachability walk (a
  shared type name would otherwise put every typed instance in one
  reachable component and silently under-report genuine orphans, the
  one failure mode this audit exists to catch) and never reported as
  orphans themselves, the same "never reported, never a bridge"
  contract `explore_excluding` documents. Backed by the new additive
  `Context::unreachable_from_excluding` (the same
  monomorphized-`visible`-closure pattern as `explore_excluding`, so
  the unfiltered path pays nothing); gated, like every §6.3 exclusion,
  on document existence alone, never `mode` — a schema-free context
  answers byte-identically to before.
- Schema metrics and a documentation reference page (#388, S10 of
  #218's ADR 0009 split §15) — closing the split: strict/warn's actual
  effect was previously invisible on `/metrics`, and the feature had no
  reference page or README mention. A closed `SchemaOutcome
  {Ok, Warned, Refused}` (`src/metrics.rs`, the same `const ALL`/
  zeros-always-emitted discipline `RerankOutcomeKind` uses) backs
  `taguru_schema_checks_total{outcome}`, counted only at the two write
  entrances a schema actually gates — `POST
  /contexts/{name}/associations` and a real (non-preview) `POST
  /import`/`taguru import` apply — for a context with an installed
  schema document (ADR 0009 §6.3's single condition, never `mode`); a
  schema-free context never touches it, so `ok` means "checked, no
  violation," not "no schema." `?dry_run=true`/`preview_batch` and
  `POST /schema/validate`/`/schema/audit` are diagnostics, not write
  gates, and are deliberately excluded — otherwise a validate-then-
  apply workflow would double-count the same refusal;
  `predicted_schema_rejection` now takes a `CheckPurpose` so its two
  callers (`apply_batch`, `preview_batch`) cannot disagree about which
  is which. `SchemaCheck::outcome` (`src/schema/check.rs`) is the one
  place §7.2 step 7's dispatch is named, so the metric can never
  describe a check differently than the check itself decided.
  `taguru_context_schema_violations_total{context}` is the per-context
  breakdown, riding the existing `PerContextMetrics {Off, All, Top(n)}`
  opt-in-and-bounded pattern behind `TAGURU_METRICS_PER_CONTEXT` — no
  new env var — backed by a plain `AtomicU64` on `Entry` (not
  `ContextUsage`, which rides the sidecar and `GET /contexts`'s wire
  shape; this is metrics-only and resets on restart). A new
  `docs/schema.html` reference page (linked into the sidebar of all 22
  existing pages plus `docs/index.html`'s card list) covers the
  document shape, the three modes, the reserved `schema:type` label,
  write-time enforcement, the HTTP/MCP surface, type-aware reads, and
  these two metric families; `README.md`, `docs/import.html`, and
  `docs/extract.html` (stale since #386 — `--schema`/
  `TAGURU_EXTRACT_SCHEMA` were undocumented, and its existing
  `--structured-output json-schema` text collides in name with the
  unrelated context schema) gain cross-links and the missing coverage.
  The file-family/downgrade hazard this feature's file family carries
  is documented under #379/#384 above, not repeated here.
- Types on `describe`/`resolve`, and type filters on `query` (#387, S9 of
  #218's ADR 0009 split §12) — the read-side minimum, closing the last
  gap between what a schema document declares and what retrieval can
  ever surface or narrow by. All three are gated by §6.3's single
  condition (an installed schema document for the context), never by
  `mode`: a schema-free context is byte-identical to today. `describe`'s
  `ConceptDescription` gains `types: Vec<String>` — every live
  `schema:type` object on the concept, collected inside the existing
  outgoing-chain walk (`Context::describe_typed`,
  `src/context/query.rs`); `schema:type` is not excluded from the label
  tally itself, only `activate`/`explore`, the vocabulary block, and the
  vocabulary audit's twin sweep are (§6.3). `resolve`'s `TieredResolution`
  gains `types: Option<Vec<String>>`, attached to the top 8 candidates
  the same one shared read `gloss` already rides
  (`Context::concept_types`); `resolve_label` candidates never carry it
  — a relation label has no type. `query` and cross `POST /query` gain
  optional `subject_types`/`object_types`: an OR-set of declared types,
  `is_a`-expanded through the schema's precomputed ancestor closures
  (`schema::expanded_type_sets`, factored out of the same live-read
  `SchemaEnv::build` already uses, so a filter can never disagree with
  what `strict` itself would treat as a concept's type) — a filter, never
  an anchor (leaving subject/label/object all unset is still refused).
  Evaluated after the position pins and before paging, so `total`
  reflects the filtered count; a schema-free target answers empty for a
  non-empty filter rather than erroring, evaluated per-context in the
  cross variant. Explicitly out of scope, per the ADR: using types to
  score or rank retrieval candidates. The MCP `describe`/`resolve`/`query`
  tools and the core Python and TypeScript SDKs (`sdk/spec/surface.yaml`)
  carry the same fields/options.
- Schema vocabulary in `taguru extract` and both LangChain ingesters
  (#386, S8 of #218's ADR 0009 split §11) — the producer side of the
  schema layer, closing the last gap between what a `strict`/`warn`
  context enforces on write and what the model is ever told about it.
  `taguru extract` gains `--schema FILE`/`TAGURU_EXTRACT_SCHEMA` (the
  same document shape `{stem}.schema.json`/`GET /contexts/{name}/schema`
  persist and serve); the offline extractor has no server to fetch one
  from (ADR 0009 §13 gives it no new credential surface either), so the
  operator hands it the document explicitly, and a file that fails to
  parse or fails `schema::install`'s own checks is a startup error, not
  a silent skip. Both LangChain SDKs instead pull it live, mirroring
  `_fetch_vocabulary`'s own best-effort `NotFoundError → None` posture
  — a schema-unaware server or a schema-free context works unchanged.
  When a schema is present and its `mode != off`, `system_prompt` gains
  one block after the existing vocabulary block: the allowed entity
  type names, one `label: domain → range` line per constrained relation
  (budget-capped like the vocabulary block, live-vocabulary relations
  first), and the instruction to assert types on the reserved
  `schema:type` label — deliberately never rendered as a JSON Schema
  `enum`, so a schema-constrained model can still propose a new
  relation. `PROMPT_VERSION` bumps 2 → 3 in all three producers
  (non-negotiable: a cached output from the schema-free prompt must
  never be silently reused now that a schema can shape it). A new
  `schema_output_issues`/`schemaOutputIssues` — structurally a sibling
  of `cross_output_issues`, same union-before-judgment, per-output-index
  shape — judges domain/range and `closed_labels` violations across the
  full answer set the same way `schema_issues`/`SchemaEnv`
  (`src/schema/check.rs`) already does server-side, and feeds the
  existing corrective-retry machinery unchanged: one targeted corrective
  turn per offending output, never a second round. The core Python
  and TypeScript SDKs gain `Context.get_schema()`/`Context.getSchema()`
  (`GET /contexts/{name}/schema`, `sdk/spec/surface.yaml`) as the
  client method both LangChain ingesters' `_fetch_schema`/`fetchSchema`
  call.
- `POST /contexts/{name}/schema/audit` and `POST
  /contexts/{name}/schema/validate` (#385, S7 of #218's ADR 0009 split
  §10). `audit` judges every live association against the resident
  document; `validate` takes a *proposed* document instead and never
  persists it — the pre-flight §7.1 promises before a `strict` flip.
  Both share one judgment (`schema_audit`, `src/api/schema.rs`) built
  on the same `schema_issues`/`SchemaEnv` pure check every write
  entrance already uses (S3, #381), so a finding here is exactly what
  `strict` would refuse for the identical fact. Deliberately
  mode-independent: §7.1's whole reason for this route to exist is that
  pre-existing violations are otherwise invisible, so `audit`/`validate`
  judge as `strict` would regardless of the document's actual `mode` —
  an `off` or `warn` context reports the same violations a `strict` one
  does. Five candidates-not-verdicts sections in one `DriftAudit`-shaped
  response, framed exactly like `audit_vocabulary`'s own doc — nothing
  is ever auto-applied: `violations` (domain/range mismatches, the only
  section that pages, worst-magnitude-first like every other match
  list), `untyped_concepts`, `undeclared_types` (§6.2, always reported
  regardless of `closed_labels`), `unknown_labels` (§6.4, only under
  `closed_labels`, never naming `schema:type` itself), and
  `reserved_alias_conflicts` (§6.3 guard 2's install-time bullet, read
  back — only reachable through `validate`, since `PUT /schema` itself
  already refuses to install over such a conflict). Deprecated-relation
  usage is explicitly **not** in scope here — §9.2 defers it until a
  follow-up ADR gives the document a field to mark a relation
  deprecated. Both routes are `Role::Read` and O(edges) with no cheap
  variant, joining the unconditional heavy-ops group beside
  `audit_vocabulary`/`compact_context` rather than `audit_drift`'s
  conditional-extension pattern. `audit_schema`/`validate_schema` MCP
  tools round-trip onto the same two routes.
- The `taguru_schema` export/import stream record and its replication
  parity (#384, S6 of #218's ADR 0009 split §13). `export::render`
  emits it as the FIRST line of a context's stream, only when the
  context has a schema and `mode != off` — a schema-free export, or
  one left in `off`, is byte-identical to before. `parse_stream` gains
  the record kind (`Stream.schemas`), `deny_unknown_fields` on every
  field (unlike a group record, none defaults — matching
  `SchemaDocument`'s own at-rest posture), and refuses an unread
  `taguru_schema` version in `parse_group`'s exact wording shape
  (`"taguru_schema N is not a version this taguru reads (it reads
  1)"`). Schema records install AFTER every batch of a stream, BEFORE
  any group — a record can name a context a batch of the SAME stream
  just created, and a group can rely on the schema already having
  landed — each installing independently through the same
  `AppState::put_schema` `PUT /schema` uses, so the first one that
  fails refuses the request right there with every batch before it
  already durable (unlike a group record set, which validates whole
  before any of it applies). `POST /import`'s response gains an
  additive `schemas: [{context, mode, types, relations}]` (omitted
  when the stream carried none — every existing response byte-
  identical); `taguru import --json` matches. `taguru router` gives a
  schema record its own routing: unlike a group record it is never
  broadcast, only sent to the one shard owning its context.
  `version_facts()`'s existing `schema_formats` gains its first real
  consumer: `export --url` and `import --url` (the latter only when
  the stream actually carries a schema record) read the peer's `GET
  /version` and refuse before a byte ships — naming both sides — when
  the peer cannot carry this build's schema format, replacing what
  used to be a schema-carrying stream falling through an old server's
  `parse_stream` to a misleading "not a batch header" refusal. A
  schema-free export/import is unaffected. **Downgrade hazard**, named
  per ADR 0009 §5.1: an older binary's `context_files` is a shorter
  array with no `{stem}.schema.json` entry, so downgrading past this
  change requires deleting any stray `.schema.json` files by hand —
  the older binary will not delete, move, or hydrate them itself.
- `strict`/`warn` schema enforcement on `POST /import` and `taguru
  import` (#382, S4 of #218's ADR 0009 split — the first write entrance
  to call S3/#381's `schema::schema_issues`; `POST
  /contexts/{name}/associations` is S5/#383). A new
  `predicted_schema_rejection`, checked right after
  `predicted_alias_rejection` and shared verbatim between `apply_batch`
  and `preview_batch` so a dry run can never disagree with the real
  import: `strict` refuses a batch whose associations would violate the
  context's schema — 400 `invalid_argument` (409 `conflict` for a
  batch's own `labels` alias resolving to the reserved `schema:type`,
  mode-independent per ADR 0009 §6.3), before anything mutates
  (`nothing_written`, or `durable_prefix` naming how many earlier
  batches in the stream already landed), with a path-addressed `Issue`
  per violation (`batches[{b}].associations[{a}].subject`/`.object`,
  `kind: "domain"`/`"range"`). `warn` applies the batch and reports
  instead: `ApiResponse` gains an additive `issues` array (present only
  under `warn` with at least one violation — every other response,
  `off` included, is byte-identical to before), and `ImportOutcome`
  gains `schema_violations: usize`, the true count surviving `issues`'
  own truncation. `off` and a schema-free context are unaffected —
  `predicted_schema_rejection` returns before a single lock is taken.
  `taguru import`'s report line gains `, schema warnings: N`; a remote
  `--url` run's per-chunk summary line does too. Wire fixture
  (`tests/fixtures/wire/http/import.json`) and both SDKs'
  `ImportOutcome` (`schema_violations`, defaulted/optional so an older
  server's response still decodes) updated to match.
- The reserved `schema:type` label's remaining namespace guards, its
  three read-side exclusions, and the shared pre-write check (#381, S3
  of #218's ADR 0009 split — library-level only, no write entrance
  wired yet, that is S4/#382 and S5/#383). `POST /contexts/{name}/aliases`
  now refuses a `labels` alias resolving to `schema:type` once a schema
  document exists for the context, in every mode including `off` (the
  gate is "a document exists," never "mode != off," per ADR 0009 §6.3).
  Once a schema exists, `schema:type` is invisible in three places it
  would otherwise quietly distort: `POST /contexts/{name}/explore` and
  `/activate` (plus the `assemble-evidence` endpoint's own activate
  lane) never traverse it — a type name is a hub, so without this a
  neighborhood search would put every instance of one type a couple of
  hops from every other; `GET /contexts/{name}/labels`'s default page
  and `?prefix=` both omit it; and `POST /contexts/{name}/vocabulary/audit`
  (and `audit_drift?include_twins`) never proposes a type name as a
  concept-spelling fork candidate. A schema-free context is unaffected
  in all three places — the exclusion costs one extra lock probe
  (`AppState::hidden_label`) and nothing else. `taguru extract`'s
  accumulated relation-label vocabulary (the `system_prompt` block a
  producer sees) also never offers `schema:type`, unconditionally,
  since extract has no notion of whether a target context has a schema
  at all. New library-level pieces, none yet reachable from a write
  path: `Context::explore_excluding`/`activate_excluding`/
  `label_page_excluding`/`canonical_concept` (additive siblings of the
  existing methods, so the published `taguru` crate's signatures are
  unchanged), and `schema::schema_issues` — the one pure function ADR
  0009 §7.2's `TypeEnv` union and §8's two new `Issue` kinds
  (`"domain"`, `"range"`) compile down to, built so the two future write
  entrances share it and cannot drift apart.
- `GET`/`PUT /contexts/{name}/schema` (#380, S2 of #218's ADR 0009
  split — the management routes over S1's file family; still no
  enforcement against the graph, that is S3/#381). `PUT` installs a
  schema document wholesale — `schema::install`'s validation (version,
  caps, `is_a` cycles/depth) plus a newly-added guard refusing a
  `relations` entry named `schema:type` (the reserved type-assertion
  label, ADR 0009 §6.3) and a migration-boundary guard refusing the
  install when an already-persisted `label_alias` resolves to that same
  reserved label. A successful `PUT` bumps the context's `config`
  revision and re-mints `cache_identity` under the entry write lock —
  durable write order is revision-then-content, so a crash between the
  two always fails toward extra cache invalidation, never a served
  mismatch — and is a no-op (nothing bumped, nothing re-minted) when
  the document is byte-identical to what is already installed. `GET`
  answers 404 `no_schema` for a context that never installed one,
  distinct from 404 `no_context` for a missing context (ADR 0009 §6.3's
  load-bearing distinction). `DirectoryEntry` gains a read-only,
  additive `schema_mode: Option<String>` field (`GET /contexts` and
  `GET /contexts/{name}`), echoing the installed document's `mode`
  (`null` before install). Auth: `GET` is `Read`, `PUT` is `Write` (an
  ingest-loop verb, not Admin) — both replica-refused/scoped like every
  other context route.
- The optional per-context schema document's on-disk file family (#379,
  S1 of #218's ADR 0009 split — foundation only: no enforcement, no
  `PUT`/`GET` route yet). A new standalone `{stem}.schema.json`
  (`SCHEMA_VERSION: u64 = 1`, `mode`/`closed_labels`/`types`/
  `relations`, `is_a` cycle/depth validation with an `MAX_TYPE_DEPTH =
  8` ancestor-closure precompute) follows `GroupRecord`'s
  write-then-rename pattern, with one deliberate divergence: a schema
  file that is unreadable, does not parse, does not validate, or whose
  digest disagrees with what `ContextMeta.schema_digest` recorded — in
  either direction, including a digest recorded with the file itself
  missing — refuses the boot outright, never a fresh-empty-record
  fallback, since an empty schema is indistinguishable from `mode: off`
  and would silently disable `strict` for a context whose operator
  explicitly turned it on. A schema-free context (no file, no recorded
  digest) boots byte-identical to every context before this change. Widens
  `context_files` from nine entries to ten (schema last, so a missing
  or lagging schema file never blocks a context rename) and adds
  `schema_formats: [1]` to `GET /version`/`version_facts()` beside
  `batch_formats`. **Downgrade note**: a data directory touched by this
  version may carry stray `{stem}.schema.json` files an older binary's
  nine-entry `context_files` will not delete on `DELETE
  /contexts/{name}` or move on rename — harmless litter on a writer
  (remove by hand before downgrading), automatically swept on a
  replica's next `hydrate_shared`.
- `compact --dry-run` and `compact --json`, `import --json`, and
  `inspect --json` (#371, split from #248's flag-consistency audit — the
  fuller mechanical rollout of `--dry-run`/`--parallel`/`--json` across
  every subcommand was reconsidered and NOT done; see the issue for what
  was left out and why). `compact --dry-run` reports each context's
  standing dead weight (`dead_edges`, `dead_ratio`, `arena_slack`,
  `dead_attributions`, `footprint_bytes`) without rewriting anything,
  offline and with `--url` alike — the `--url` case needed no server
  change, since `GET /contexts` already carries these per-context stats
  (`ContextStats`); a cold/remote row is marked `stats_are_snapshot` since
  its numbers are the last-saved snapshot, not a live recomputation.
  `compact --json` without `--dry-run` and `import --json`'s successful
  batches reuse existing HTTP response types — `MaintenanceCompactionEntry`
  and `ImportOutcome`/`ImportStreamOutcome`/`GroupImportOutcome` — rather
  than inventing new schemas, so the CLI's structured output and `POST
  /contexts/{name}/compact`/`POST /import`'s own bodies can't drift apart.
  `compact --dry-run --json` answers with a new `DeadWeight` shape instead
  (there is no HTTP endpoint that previews dead weight to reuse), and
  `import --json` adds a small CLI-only `error`/`failed_batches` envelope
  around the reused batch/group arrays so every `--json` exit path —
  including a refused batch, a validation failure, a registry that
  wouldn't boot, or a remote transport/refusal error — prints exactly one
  parseable JSON document, never silent stdout. `import --dry-run --json`
  offline is the one exception among successful runs: it never boots the
  registry (the read-only-without-a-lock property `--dry-run` already
  had), so it can't know `created`/`retracted` the way the server's own
  `?dry_run=true` (which does boot, via `preview_batch`) can — those
  fields report 0/false rather than a guess, and `groups` is always
  absent, documented in `--help`. `inspect --json` (`InspectReport`/
  `ContextRow`/`GroupRow`/`Notice`/`Totals`) is the only new schema built
  for a command with no HTTP counterpart to reuse at all (ADR 0002 §6
  rules out a remote `inspect`) — built alongside the existing
  human-readable report from the same computed values in the same scope,
  never a second pass over the data, so the two renderings cannot
  disagree about what was found.
- Cross-connector observability (#353, implementing ADR 0007 §11 and
  completing #217's observability requirement): every connector driver now
  shares one event/summary shape instead of `sync_object_storage` (#351)
  being the only one with any. New
  `taguru_langchain.ingest_connectors.observability`: `RunReport` (the
  seven-state `discovered`/`unchanged`/`parsed`/`extracted`/`imported`/
  `skipped`/`failed` tally — each source counted once, under its LAST
  phase only — plus `duration_ms`/`interrupted`, and
  `tags_dropped`/`deleted_detected`/`retracted` for connectors that use
  them), `SourceEvent` (one phase transition; `to_dict()`/
  `RunReport.events_jsonl()` render the same JSONL shape
  `taguru extract`'s own diagnostics sidecar uses), `RunRecorder` (the
  shared bookkeeping, including `attached()` — a scoped, chaining
  `TaguruIngester.on_event` hook that reports the `extracted` phase from
  `ImportStarted` without ever losing a caller's own already-installed
  callback), and `SourceEventSink` (an append-only per-source JSONL
  sidecar, `events_out=` on both drivers below, truncate-on-open like
  `DiagnosticsSink`, written even under `dry_run=True` since it is a dry
  run's entire product). New `taguru_langchain.ingest_connectors.
  references`: `sync_references`/`plan_references`/`default_connectors` —
  the local-file/`http(s)://` counterpart to `sync_object_storage`, for
  every non-S3 connector (`.md`/`.txt`/PDF/HTML/DOCX/PPTX). Classifies a
  reference's kind (path vs. URL) before ever asking a connector whether
  it "supports" the reference — every non-HTML connector's own
  `supports()` checks only the extension, so a naive dispatch would hand
  `https://example.com/a.md` to `open()` as a local path. Implements ADR
  0007 §11's per-kind `--dry-run` table: a local file is `unchanged` only
  when a new `FileProbeCheckpoint` (cheap `stat`-only metadata, mirroring
  `S3ObjectCheckpoint`) matches, `parsed` on any mismatch (never a false
  `unchanged`); a URL is always `parsed` — no `HEAD`, no network access at
  all under `dry_run`. A reference resolving to a source id already
  claimed earlier in the same run gets the new `duplicate_source`
  diagnostic and is never fetched — `RunRecorder.duplicate()` records it
  without disturbing the winning occurrence's own tally. An HTTP redirect
  is handled by `RunRecorder.retarget()`: `discovered` keeps the
  pre-redirect URL (the honest history), every later phase and the tally
  itself move to the post-redirect one, and the reference counts exactly
  once either way. New `FileProbeCheckpoint`/`FileProbe` in
  `taguru_langchain.ingest_connectors.checkpoint`.
- PPTX connector and an external OCR adapter boundary (#352, implementing
  ADR 0007 §10 and completing #217's Office/OCR requirements): `PptxConnector`
  in `taguru_langchain.ingest_connectors.pptx`, reading `.pptx` files — `pip
  install "langchain-taguru[pptx]"` for its `python-pptx` dependency, kept
  optional per ADR 0007 §3/§4's packaging decision, the same one
  `DocxConnector`'s `python-docx` already follows. A slide's shapes are
  walked in document order, recursing into a group shape's own nested
  shapes; every non-empty text-frame paragraph and every table (rows joined
  with `\n`, cells with `" | "`, one paragraph per table) carries a
  `{"kind": "slide", "value": ...}` locator. Unlike `DocxConnector` (whose
  one-locator-per-paragraph budget goes to tables, since a DOCX has no
  page-like structure to spend it on instead), a PPTX slide already has a
  number, so this connector spends that budget distinguishing a slide's
  body from its speaker notes instead: notes are read as their own
  paragraph(s), each carrying `{"kind": "speaker_notes", "value": ...}`
  rather than being folded into the paragraph next to it (ADR 0007 §7.3). A
  slide's title is read like any other paragraph (same `slide` locator as
  its neighbors) and additionally becomes the paragraph-anchored `section`.
  No OCR engine ships: a presentation left with no extractable text (an
  image-only deck) is `ocr_required` with empty `text`. A chart, a SmartArt
  diagram, and an embedded/linked OLE object are each unreachable through
  this connector's own shape walk — named in a single `partial_extraction`
  diagnostic rather than silently short-changed. Only `.pptx` is read;
  `.ppt` (legacy binary) and `.pptm` (macro-enabled) are both
  `unsupported_format`. Also new,
  `taguru_langchain.ingest_connectors.ocr`'s `OcrAdapter` (ADR 0007 §10): the
  external OCR engine boundary a connector calls out to when one is
  configured — no OCR engine ships in any connector or this package. Given
  the raw document bytes and the locators naming which pages/units are
  unusable, an adapter returns whatever text it recovered for them, each
  still tagged with the locator it was asked about (an adapter is itself
  just another producer of ADR 0007 §5's normalized-document contract, for
  the pages it recovers). `PdfConnector` gains a new `ocr_adapter=`
  parameter (issue #348's own connector, wired here): it offers a
  configured adapter exactly the pages its own `min_chars_per_page`
  threshold found unusable, never the whole document, and splices back only
  a recovered unit that both names a page it actually asked about and
  clears that same threshold — an adapter's own exception, an unrequested
  page, or text too thin to count, all degrade to the unconfigured-adapter
  behavior for the page(s) involved, never a hard failure. Configuring,
  swapping, or removing an adapter changes `PdfConnector`'s own
  `parse_options_digest`, so a §6.3 connector-level checkpoint's prior skip
  decision is correctly invalidated. No change to `src/`, `http_contract`,
  or `mcp_contract` — this connector, like #348-#351's, is entirely
  client-side per ADR 0007 §3/§4's packaging decision.
- S3 (object-storage) connector (#351, implementing ADR 0007 §9):
  `S3Connector`/`sync_object_storage` in
  `taguru_langchain.ingest_connectors.s3`, plus the
  `taguru_langchain.ingest_connectors.objectstore` store boundary
  (`S3ObjectStore`, optional `boto3` dependency via the new `s3` extra —
  `pip install "langchain-taguru[s3]"`, the same packaging decision
  `PdfConnector`/`DocxConnector` already follow — and `FileObjectStore`,
  stdlib-only, the `file://` backend this package's own tests and an
  air-gapped deployment both use in place of a live bucket). Each listed
  object is dispatched by extension (falling back to content-type) to
  whichever installed connector above handles it, then re-stamped onto the
  S3 source id (`s3://bucket/key`) — the delegate's own
  `fingerprint_inputs` (parser/version/raw content hash/options) is kept
  untouched. A two-layer checkpoint composes with (never replaces)
  `CheckpointStore`: a cheap listing-metadata check (`version id` >
  `content hash` > `(size, last-modified)` > bare `ETag` as the last
  resort — an `ETag` alone is never the first choice, since some
  S3-compatible stores compute it in a way that isn't a reliable content
  hash) skips the fetch entirely when nothing changed; a second check
  skips the model call/import when the fetched-and-parsed content is
  unchanged despite a metadata bump. Credentials always come from
  `boto3`'s own standard chain — no parameter anywhere in this path
  accepts an access key/secret directly, and none ever reaches a
  checkpoint, batch file, log line, or Taguru source metadata. Object
  tags map onto `metadata.tags`, capped and drop-counted like every other
  per-source limit, never silently truncated. Deletion is `report`-only
  by default (a vanished object is only counted, never retracted);
  `deletion_policy="retract"`/`"mirror"` are both explicit opt-in, backed
  by a persisted prefix inventory that degrades to "nothing to compare
  against" — never a false deletion — on its own absence or corruption.
  `dry_run=True` reports discovered/would-fetch/unchanged without any
  network access, parse, ingest, or checkpoint/inventory write. No change
  to `src/`, `http_contract`, or `mcp_contract` — this connector, like
  #348-#350's, is entirely client-side per ADR 0007 §3/§4's packaging
  decision.
- DOCX connector (#350, implementing ADR 0007 §7/§8): `DocxConnector` in
  `taguru_langchain.ingest_connectors.docx`, reading `.docx` files — `pip
  install "langchain-taguru[docx]"` for its `python-docx` dependency, kept
  optional per ADR 0007 §3/§4's packaging decision, the same one
  `PdfConnector`'s `pypdf` already follows. The document body is walked in
  real document order (paragraphs and tables interleaved via python-docx's
  own `iter_inner_content()`, never `document.paragraphs`/`.tables`
  separately); a heading is recognized by its `Heading N`-named style or,
  falling back, its own `w:outlineLvl`, and its breadcrumb becomes a
  `section` (`"Guide > Installation"`, the same convention `HtmlConnector`
  already uses). A table — top-level or nested inside another table's own
  cell — becomes exactly one paragraph (rows joined with `\n`, cells with
  `" | "`) carrying a `{"kind": "table", "value": ...}` locator (`"3"`, or
  `"3.1"` for a table nested inside table 3's own cell); an ordinary body
  paragraph never carries a locator, so "this paragraph has a locator"
  means "this paragraph is a table" for any citation reading this
  connector's `locators` — the opposite trade-off from `HtmlConnector`'s own
  `fragment` locator, since a DOCX has no page/anchor of its own to spend
  ADR 0007 §7.2's one-locator-per-paragraph budget on instead. No OCR
  engine ships (ADR 0007 §10): a document left with no extractable text (an
  image-only `.docx`) is `ocr_required` with empty `text`. A
  password-protected `.docx` is recognized by its own MS-OFFCRYPTO
  OLE2/CFB container signature and reported `encrypted` before ever being
  opened as a zip — never misreported as `corrupt` — while a
  restricted-editing password (`w:documentProtection`, a weaker,
  non-encrypting mechanism) is correctly left alone. Footnote/endnote/
  comment text and text-box content are each unreachable through this
  connector's own paragraph walk (`python-docx` has no read API for the
  first three, and text-box content lives in a nested `w:txbxContent` a
  paragraph's own run text never descends into) — named in a single
  `partial_extraction` diagnostic rather than silently short-changed. Only
  `.docx` is read; `.doc` (legacy binary) and `.docm` (macro-enabled) are
  both `unsupported_format`. No change to `src/`, `http_contract`, or
  `mcp_contract`.
- HTML connector (#349, implementing ADR 0007 §7/§8): `HtmlConnector` in
  `taguru_langchain.ingest_connectors.html`, reading both a local
  `.html`/`.htm`/`.xhtml` file and an `http(s)://` URL fetch (via `httpx`,
  now a direct dependency of `langchain-taguru` — already transitive
  through `taguru`) — no new optional extra, parsing is stdlib
  `html.parser` only. Boilerplate (script/style/nav/aside/hidden regions,
  and a page's own header/footer when no `<main>`/`<article>` scopes the
  content) is stripped before `text` is built; the heading hierarchy
  survives as a breadcrumb `section` per paragraph (`"Guide >
  Installation"`, since `sections` is flat); and each heading's own `id`
  (or its nearest `id`-bearing ancestor's) becomes a `{"kind": "fragment",
  "value": ...}` locator on every paragraph up to the next heading —
  combined with `metadata.canonical_url`, a citation can point at a real
  in-page deep link. A URL fetch's source id is the *final*,
  fragment-stripped, canonicalized URL (ADR 0007 §6.1); a page's own
  `<link rel="canonical">`, when present, only ever populates
  `metadata.canonical_url`, never substituted for the source id itself,
  since a page can claim any canonical and two distinct pages claiming the
  same one would otherwise collide. A page left with no extractable text
  after boilerplate removal (image-only, an unrendered JS-shell SPA) is
  reported `ocr_required` with empty `text`; a 4xx/5xx response, a
  non-HTML `Content-Type`, a raw body over `max_file_bytes` (streamed,
  refused mid-fetch), a per-phase `timeout`, or the total fetch exceeding
  the separate `max_total_seconds` wall-clock budget are each their own
  diagnostic (`unreadable`/`unsupported_format`/`content_too_large`) —
  never a raised exception, including for a pathologically deep tree that
  would otherwise raise `RecursionError`. By default, a URL fetch also
  refuses any destination (including one reached only via a redirect)
  that resolves to a private, loopback, link-local, or multicast address,
  so an otherwise-trusted URL cannot be turned into a probe of
  `localhost` or a cloud metadata endpoint by a redirect the origin
  server controls; `allow_private_networks=True` disables this for a
  caller that intentionally targets one. An `<iframe>`/`<frame>` whose
  content was not fetched is named in a `partial_extraction` diagnostic
  rather than silently dropped. A Windows drive-letter path
  (`C:\docs\a.html`) is recognized as a local path rather than
  misclassified by its `urlsplit` scheme. Nested `<table>`s and a
  `{"kind": "table"}` locator are out of scope for this connector (ADR
  0007 §7.3's table locator is left to a future revision). No change to
  `src/`, `http_contract`, or `mcp_contract`.
- PDF connector (#348, implementing ADR 0007 §7/§8/§10): `PdfConnector`
  in `taguru_langchain.ingest_connectors.pdf`, the first standard format
  connector built on #347's protocol — `pip install
  "langchain-taguru[pdf]"` for its `pypdf` dependency, kept optional per
  ADR 0007 §3/§4's packaging decision. Emits one `{"kind": "page",
  "value": N}` locator per paragraph, derived from the PDF's own page
  boundaries (never from `taguru extract`'s chunking, ADR 0007 §7.4); its
  outline (bookmarks), when present, becomes `sections` and the document
  `title`. No OCR engine ships (ADR 0007 §10): a page whose extracted
  text falls under a connector-documented, configurable per-page
  character threshold (`min_chars_per_page`, default 16, after
  whitespace normalization) is named in an `ocr_required` diagnostic with
  empty `text` for that page's contribution — never silently passed
  through as low-quality text — leaving the external OCR adapter
  boundary to #352. Encrypted PDFs requiring a user password this
  connector does not have (a PDF unlockable with an empty user
  password — owner-restrictions-only — extracts normally instead) and
  structurally corrupt PDFs are reported as `encrypted`/`corrupt`, a
  single page's own decode failure
  as `partial_extraction` without failing the rest of the document, and
  a raw file over `max_file_bytes` (default 64 MiB) or extracted text
  over `MAX_PASSAGE_BYTES` (8 MiB) as `content_too_large` — never a
  raised exception. No change to `src/`, `http_contract`, or
  `mcp_contract`.
- Connector protocol and normalized document contract (#347, implementing
  ADR 0007 §5/§6/§8): a `taguru_langchain.ingest_connectors` submodule
  (no new Rust dependency, no new binary — `langchain-taguru` reuses
  `TaguruIngester`/`CheckpointStore` directly, per ADR 0007 §3/§4's
  packaging decision) defining `ConnectorDocument` — the one shape every
  standard connector (PDF/HTML/DOCX/S3, tracked as #348-#352) produces:
  paragraph-joined `text`, paragraph-indexed `sections`/`locators`,
  `metadata`, `fingerprint_inputs`, and a closed `diagnostics` vocabulary
  (`unreadable`, `unsupported_format`, `encrypted`, `corrupt`,
  `ocr_required`, `source_id_too_long`, `content_too_large`,
  `partial_extraction`) — a non-empty `diagnostics` with an empty `text`
  is the required encoding of "nothing usable was extracted," never a
  silently empty passage. Source id derivation follows ADR 0007 §6.1
  (`path`, `path#fragment`, mandatory URL canonicalization stripping
  userinfo and signed-query credentials); a connector's own fetch/parse
  work gets an independently resumable `ConnectorCheckpoint` (§6.3),
  layered over `CheckpointStore` under its own key namespace so it never
  collides with `TaguruIngester`'s own chunk checkpoint. `.md`/`.txt`
  ship as the reference connector (`TextFileConnector`, extracting ATX
  headings as sections), wired end to end via `ingest_connector_document(s)`
  into `TaguruIngester.ingest_text`'s new `sections=`/`locators=`
  parameters (`aingest_connector_document(s)` into `aingest_text`'s) —
  which, in turn, `IngestOutcome.sections_stored`/`sections_dropped`/
  `locators_stored`/`locators_dropped` now report. ADR 0007 §6.2's
  `locator_digest` addition to `taguru extract`'s own manifest fingerprint
  is deliberately not part of this issue: the staleness it guards against
  is specific to `taguru extract`'s Rust-side manifest skip, which
  `TaguruIngester` never takes (every ingest re-renders and re-imports
  its batch). No change to `src/`, `http_contract`, or `mcp_contract`.
- Typed citation locators (#346, implementing ADR 0007 §7): a new,
  independent, paragraph-indexed `locator: {kind, value}` — a page,
  slide, sheet, table, or other position — alongside the existing
  free-text `section` heading label. Unlike `section`, a locator does
  not extend to the next paragraph. Landed as a new batch line
  (`{"paragraph": N, "locator": {"kind": "page", "value": "12"}}`),
  a new `locators` map on `POST /contexts/{name}/sources`, and a new
  optional field on `Citation` and every `attributions[]` entry
  (`recall`/`query`/`explore`/`activate`/`unreachable_from`/
  `/retrieve`'s citations) — never omitted, `null` when absent, per
  ADR 0005 §4's compatible-optional-field-addition classification.
  `taguru export`/`taguru import` round-trip it losslessly. Python/
  TypeScript SDKs gain the `Locator` type and `store_passages`/
  `storePassages`'s new `locators` option. `http_contract`/
  `mcp_contract` stay `1`.
- OpenTelemetry tracing for the whole composed retrieval loop (#224,
  implementing ADR 0008): where previously only three spans existed
  server-wide (`request`/`embed`/`rerank`), `taguru.retrieve` and
  `taguru.assemble_evidence` now each export a full span tree — a phase
  span per step (resolve/describe/query/activate/citations/passage
  fallback), and passage search nested further into
  `taguru.search.bm25`/`.ann`/`.fuse` lane spans — so a slow or
  degraded `POST /mcp` can be diagnosed from one trace instead of
  guessed at from a flat request span. Skip/degrade/cache decisions are
  recorded as `taguru.skip`/`taguru.degrade`/`taguru.cache` events
  carrying a stable `taguru.reason` code, never a raw string; attribute
  values are bound to existing `/metrics` enum spellings so no parallel
  vocabulary can drift out of sync. Context propagation is now
  bidirectional everywhere it previously only extracted: router →
  shard fan-out (`taguru.shard_call`) and the stdio bridge
  (`taguru-mcp`, via optional `params._meta.traceparent`) both inject
  their own current span outbound rather than passing inbound headers
  through bare, and `tracestate` now forwards through the router
  (previously dropped). Two real defects this closed along the way:
  an embedding-provider degrade no longer paints the whole request
  span `ERROR` for what is actually a successful, merely-degraded
  retrieval (`.with_error_events_to_status(false)`, plus no span-event
  field is ever named `error` going forward); and
  `TAGURU_LOG_SEARCHES=1` combined with OTLP export can no longer leak
  a raw question into a span event (a target-level export firewall
  forces `taguru::search` `OFF` on the OTel layer regardless of level,
  verified by a sentinel integration test). Fully opt-in
  (`OTEL_EXPORTER_OTLP_ENDPOINT`, as before); disabled, every new span
  call short-circuits to `Span::none()` without opening the tracing
  registry's storage. `http_contract`/`mcp_contract` are unaffected —
  spans and events carry no wire-visible behavior change. See
  [Tracing](https://t0k0sh1.github.io/taguru/tracing.html).
- Python/TypeScript SDK tracing parity (#224): `retrieve()` composes
  the identical client-side span tree the server's own
  `taguru.mcp.retrieve` does, sharing one reason-code vocabulary
  pinned in `sdk/spec/tracing.yaml` and asserted by both languages'
  test suites. Both SDKs treat OpenTelemetry as strictly optional and
  add no required dependency: Python via the new `taguru[otel]` extra
  (soft `opentelemetry-api` import; `taguru._tracing` no-ops without
  it), TypeScript via an optional peer dependency loaded through a
  lazily cached dynamic `import()` and excluded from the bundle
  (`tsup --external @opentelemetry/api`). Neither SDK opens a
  client-side HTTP span for the request itself, and neither ever calls
  `set_tracer_provider`/`setGlobalTracerProvider` — that stays the
  host application's call.

### Changed
- **Breaking (SDKs):** `add_associations`/`addAssociations` returns
  `AddAssociationsResult {applied, issues, schema_violations}` instead
  of the bare applied count, and `BatchApplyResult`/`ImportResult` gain
  `issues`/`schema_violations` fields (`ImportResult` also `schemas`,
  one `SchemaImportOutcome` per `taguru_schema` record the stream
  restored). Both SDKs previously unwrapped only the envelope's
  `result`, which made ADR 0009 §8.3's `warn`-mode carrier — the
  `issues`/`schema_violations` fields riding *beside* `result` on a
  write whose associations violated the schema — unreachable through
  the SDK by any means: a `strict` refusal's issues survive in the
  error body, but flipping a context to `warn` silently hid the same
  violations from SDK callers, the exact asymmetry §8.3's "identical
  `Issue` values in both modes" contract exists to prevent. Migration:
  `applied = ctx.add_associations(ops)` becomes
  `ctx.add_associations(ops).applied`; a caller that ignored the
  return value is unaffected, and every new field is empty/zero for
  `off` mode, no schema, a conforming write, or a server predating the
  fields.
- `ManifestEntry`/`CheckpointFingerprint` (Rust) and their SDK
  checkpoint-fingerprint twins gain a `schema_digest` field (#386, S8 of
  #218's ADR 0009 split §11), so that swapping in a different schema
  document for `taguru extract`/both LangChain ingesters re-extracts
  even when the source text is byte-identical. On-disk format change:
  an entry from before this field existed defaults to `""` and still
  matches a schema-less rerun, the same precedent `structured_output`/
  `lossy` already set.
- `sync_object_storage` (#351) is rewritten onto the shared `RunRecorder`
  (#353) and gains an `events_out=` parameter: a path (truncated on open,
  like `taguru extract`'s own `--diagnostics-out`) or an already-open text
  stream to also stream the per-source phase trail as JSONL — one UTF-8
  JSON object per line, written the moment each phase transition happens,
  never appended to across separate runs. Three observable behavior
  changes: (1) a `SourceEvent`'s `bytes` on the `parsed` phase is now the
  object's own raw byte size (matching every other connector driver's
  convention — `SourceEvent.bytes` is never the parsed text's byte count,
  which would make a sum over that column meaningless for phases that
  carry no text at all), previously `len(document.text.encode())`; (2) a
  duplicate key in one `store.list()` listing (a store bug/quirk — the
  same key appearing twice in one pass) is now recorded with the
  `duplicate_source` diagnostic instead of a silent, uncounted `continue`;
  (3) the full listing is now always drained and every object reported
  `discovered` before any object is fetched (ADR 0007 §11's "enumerate all
  discovered work before the first fetch"), rather than interleaving
  listing and fetch one object at a time — a `should_stop` interruption
  therefore no longer leaves the listing itself incomplete, and (a useful
  side effect) the run's own prefix inventory stays trustworthy and gets
  saved even after an interrupted pass, since `seen_sources` is always a
  complete snapshot regardless of where fetch/import got interrupted.
- `S3SyncReport` (`sync_object_storage`'s own report type, published by
  #351/#352) is now a deprecated alias of the new `RunReport` (#353)
  rather than its own dataclass — a slotted, frozen dataclass subclass
  re-declares its base's `__slots__` on this SDK's Python 3.10 floor (the
  `inherited_slots` fix landed in 3.11), so an alias is the only option
  correct on the whole supported range. Consumer-visible: code that
  subclassed `S3SyncReport`, checked `type(report) is S3SyncReport`, or
  relied on it carrying only S3's own fields now sees `RunReport`'s wider
  field set (`connector`, `duration_ms`, `interrupted`, `events`,
  `events_path`); `isinstance`/attribute access and every field #351/#352
  already published are unaffected.

- The no-poisoning lock policy (Cargo.toml's parking_lot rationale)
  now covers its last three server-state holdouts: `ship.rs`'s
  shipped-seq tracking, `replica.rs`'s fence-holder reporting, and
  `passages.rs`'s whole `PassageStore` move from `std::sync` to
  `parking_lot`, so a panic mid-critical-section can no longer poison
  a lock and brick the shipper's progress, the replica's
  write-refusal text, or a context's passage reads for the rest of
  the process. No wire or on-disk change.

### Fixed
- Documentation drift, in the live protocol manual first: the document
  `GET /protocol` and every MCP `initialize.instructions` actually
  serve (`src/llm-protocol.md`) had no route-table rows for
  `GET/PUT /contexts/{name}/schema`,
  `POST /contexts/{name}/schema/audit`,
  `POST /contexts/{name}/schema/validate`, or the pre-existing
  `POST /contexts/{name}/drift/audit`, no `schema_mode` in
  `GET /contexts`' documented row shape, and no `no_schema` in the
  stable error-`code` vocabulary — all three already shipped and
  fixture-pinned. All added; `docs/schema.html` now also names the
  directory row's `schema_mode` and the SDK schema methods, and its
  §6.3 exclusion list includes the coverage audit. Env-var docs catch
  up too: `docs/getting-started.html`'s table gains
  `TAGURU_PASSAGES_WAL_MAX_BYTES`, `TAGURU_AUTH_FAIL_LIMIT_PER_MIN`,
  `TAGURU_CROSS_SEARCH_CONCURRENCY`, and `TAGURU_EMBED_PARALLEL`, and
  README's MCP section documents `TAGURU_MCP_MAX_CONCURRENT_TOOLS`
  and `TAGURU_MCP_MAX_RESULT_BYTES` — previously in `taguru --help`
  and `KNOWN_KEYS` only. One stale mirror comment
  (`sdk/python-langchain/.../_extract.py`, "PROMPT_VERSION 2" over a
  `PROMPT_VERSION = 3` constant) now matches its TypeScript twin.
- `TAGURU_EXTRACT_SCHEMA`, documented in `taguru extract --help` and
  read since it shipped, was missing from `config.rs`'s `KNOWN_KEYS`
  typo lint, so an `extract --config` file setting it earned a false
  "is not a variable taguru reads (typo?)" warning while the value was
  applied anyway. Added — and because the gap survived the existing
  cli.rs consistency tests (which only see cli.rs's own usage text),
  the check is now a shared helper
  (`config::assert_usage_vars_are_known_keys`) run against every
  command's USAGE — cli, extract, compact, estimate, export, evaluate,
  ingest — with extract also gaining the reverse test that every
  `TAGURU_EXTRACT_*` key is documented in its own `--help`.
- More protocol-manual drift, the same class as the schema rows above:
  `POST /contexts/{name}/rename` and `POST /groups/{name}/rename`
  (registered, MCP-exposed, auth-special-cased — but never in the
  route table), `POST /mcp` itself (the Streamable HTTP transport the
  manual never named), and `POST /flush` (previously only name-dropped
  in the admin-role list) are now documented, and a new main.rs test
  scans the router's registrations — method and path both — against
  `llm-protocol.md` so a route can no longer ship undocumented, nor a
  documented method drift from the registered one.

## [0.6.0] - 2026-08-01

### Added
- `POST /contexts/{name}/evidence` (#305, MCP: `assemble_evidence`,
  implementing ADR 0006 §5/§10/§11/§13.1-13.2): opt-in evidence
  assembly over the composed resolve/query/activate/search_passages/
  cite_passage fan-out `retrieve` already runs, plus an opt-in
  community-summary search — normalizes every graph association, graph
  activation, passage hit, and community hit into one ranked
  (reciprocal-rank fusion over each lane's own rank, never comparing
  raw BM25/cosine/graph-weight/community scores against each other),
  deduplicated, citation-complete package under three independent hard
  budgets (item count, byte length, estimated tokens). Contradictory
  and corroborating evidence are both preserved intentionally — a
  disagreement is admitted or omitted as one atomic group, never
  split, and a fact several sources assert keeps every source named,
  never collapsed to a count. A budget too small for even the smallest
  candidate answers `200` with an empty package and every candidate
  accounted for under `omitted`/`omitted_total`/`omitted_by_reason`,
  never an error; `include_communities: true` without a derived
  artifact degrades the same way (`plan.lanes.communities.ran: false`)
  rather than refusing, since community evidence is one opt-in input
  here, not the whole point of the call the way `communities/search`
  is. `plan.reranker` reports whether an optional reranker (#307) is
  configured and ran. `retrieve` and every direct endpoint this
  feature composes are unchanged; `http_contract`/`mcp_contract` stay
  `1` (a purely additive endpoint and MCP tool, per ADR 0005 §4).
- Python/TypeScript SDK parity for evidence assembly (#306, implementing
  ADR 0006 §5.3/§10): `Context.assemble_evidence()` (Python, both sync
  and async) / `Context.assembleEvidence()` (TypeScript) call `POST
  /contexts/{name}/evidence` with the same typed request options MCP's
  `assemble_evidence` tool already exposes (`budget`, `rerank`,
  `include_communities`, …) and decode into a typed `EvidencePackage` —
  `items`/`citations`/`budget`/`omitted`/`omitted_total`/
  `omitted_by_reason`/`plan`, embedding the existing `Association`/
  `PassageHit`/`CommunityHit`/`Citation`/`LanePlan` models verbatim
  rather than minting parallel evidence-only types. `kind`, every
  `lane`, `omitted[].reason`, and `plan.reranker.reason` decode as open
  strings (Python: plain `str`; TypeScript: `Open<T>`), never a closed
  enum, so a future server-added value never breaks either SDK. Both
  SDKs' golden wire-contract tests now decode the five `evidence_*`
  fixtures (#301) through the real decoder/`unwrapEnvelope`, not just
  the structural enum check. `sdk/spec/surface.yaml` gains a matching
  `assemble_evidence` entry, CI-enforced identically to every other
  method. MCP itself needed no change — #305 already shipped
  `assemble_evidence` on both the stdio bridge and remote MCP from one
  shared tool schema.
- Optional evidence reranker (#307, implementing ADR 0006 §12): `POST
  /contexts/{name}/evidence` accepts `rerank?: {model?}` and, when a
  provider is configured (`TAGURU_RERANK_URL`/`_MODEL`/`_API_KEY`/
  `_TIMEOUT_SECS`, a Cohere/Jina-compatible `POST /rerank` endpoint —
  the same "any compatible adapter plugs in" posture the embedding
  tier already takes), reorders the already fused, deduplicated,
  near-duplicate-suppressed candidate pool immediately before
  diversity-aware admission — strictly a permutation; a reranker can
  never add, drop, or edit a candidate, and every selection invariant
  holds identically whether or not one ran. No credential or network
  access is required by default: absent `rerank`, or with no provider
  configured, selection stays exactly as deterministic as before this
  release. Any failure — unreachable, timeout, an open circuit
  breaker (mirroring the embedding tier's own, `taguru_rerank_breaker_*`
  on `/metrics`), a non-2xx status, or a response that is not a
  complete permutation — degrades to the same deterministic order
  rather than ever answering a non-2xx `POST /contexts/{name}/evidence`
  call; `plan.reranker.reason` names why in a fixed, machine-readable
  vocabulary (`not_configured`/`model_mismatch`/`empty_pool`/
  `invalid_permutation`/`circuit_open`/`timeout`/`provider_error`).
  Candidate text reaches a configured provider and nowhere else — never
  a log line, an error message, or a metric label; `taguru_rerank_outcomes_total`/
  `taguru_rerank_duration_seconds` carry only outcome tokens and
  timings. `http_contract`/`mcp_contract` stay `1` — a purely additive
  request field and response fragment (ADR 0005 §4).
- `taguru evaluate --assembly`/`--max-items`/`--max-bytes`/`--max-tokens`/
  `--rerank` (#308, implementing ADR 0006 §14): proves evidence assembly
  helps at equal budget instead of on a subjective demo, reusing #215's
  own `eval.jsonl`/`taguru evaluate` harness rather than a second
  evaluation path. `--assembly` swaps the passage lane for `POST
  /contexts/{name}/evidence`; the structural lane (`resolve` →
  `query`) never changes, so a `baseline`/`assembly` run pair stays
  comparable on coverage and lane cross-tab. `--max-items`/
  `--max-bytes`/`--max-tokens` apply the identical three ceilings to
  *both* modes — `--assembly` via the request's own `budget`, and
  `baseline` truncated client-side with the exact accounting
  `crate::api::evidence::budget` computes server-side, never a
  reimplemented approximation. Without any budget flag, `baseline`
  behaves exactly as it did before this release — no truncation, no
  `budget` block in `evaluation.json`. New metrics:
  `diversity.sources` (distinct source locators among a case's
  admitted evidence — the one metric #216 names explicitly, "source
  diversity at equal evidence budget"), `budget.items_used`/
  `.bytes_used`/`.tokens_used`/`.omitted_rate`, `latency.evidence_ms`,
  and `rerank.ran` (the configured-reranker success rate; its
  complement is the degrade rate). `diversity.sources` joins the nine
  existing case-scoped/comparison-eligible metrics as the tenth;
  `evaluate compare` now also warns (never refuses) when two runs'
  budgets differ, including one side having no budget flag at all.
  Regression thresholds for the new metrics use ADR 0004 §9.3's
  existing thresholds-file format — no new format. The default
  repository gate stays offline, deterministic, and provider-free — a
  configured reranker is opt-in exactly like ADR 0004's own
  embedding-provider suites, never required to pass. `evaluation.json`'s
  schema grows additively (`taguru_evaluation` stays `1`): `inputs.mode`/
  `.budget`/`.rerank`, and per-case `evidence`/`budget`/
  `diversity_sources`.
- `GET /version` (#300, implementing ADR 0005 §3/§6): contract-version
  discovery, auth-exempt like the other probes and answering `200`
  even while `/health` reports degraded — a compatibility check has to
  run from something the fault it might be diagnosing doesn't itself
  affect. Bare JSON naming every version dimension ADR 0005 §3
  defines: `server`, `http_contract`/`mcp_contract`
  (`{current, supported}`, both starting at `1`), `mcp_protocol`,
  `batch_formats`, `image_formats`, `communities_formats`. Router mode
  answers its own `GET /version` the same way, under the same
  "shards are homogeneous" assumption `/health`/`/protocol` already
  proxy under. The same facts are folded into `GET /protocol`'s
  `## This server` trailer and therefore into every MCP
  `initialize`'s `instructions`, so an MCP client learns them without
  a second connection.
- Both official SDKs (Python, TypeScript) declare a supported
  `http_contract` range (`taguru.SUPPORTED_HTTP_CONTRACTS` /
  `SUPPORTED_HTTP_CONTRACTS`) and run a one-time compatibility
  preflight against `GET /version` before their first real request —
  shared across every concurrent caller on a fresh client, so a
  `gather()`/`Promise.all()` of several calls doesn't let all but the
  first race past an unfinished check. Fails closed only on positive
  proof the two ranges share no version in common, raising a new
  `IncompatibleServerError` (both SDKs) that names which side to
  upgrade and the exact `pip`/`npm` command; fails open on every
  absence of information — a 404 (any server predating this endpoint,
  treated as `http_contract: 1`), a non-JSON body, a missing or
  malformed `http_contract` key — and never compares `server`'s own
  SemVer or `mcp_contract` (neither SDK speaks MCP). `wait_until_ready`
  (Python)/`waitUntilReady` (TypeScript) now surface a confirmed
  incompatibility immediately instead of stalling out the full
  timeout.
- Python's `ResponseShapeError` (ADR 0005 §9.3): the two `_decode.py`
  failure modes — a response's container shape not matching (the
  literal 0.4.0 `PassagePage` incident) and a required field missing —
  now raise this dedicated `TaguruError` subclass (also still a
  `ValueError`, purely additively) instead of a bare `ValueError`
  outside the catchable hierarchy.
- TypeScript's runtime `VERSION` export (`sdk/typescript/src/version.ts`,
  ADR 0005 §9.2): no runtime version constant existed in `src/`
  before this, so nothing local existed to compare `GET /version`
  against. Locked to the server's own version by
  `sdk/spec/check_versions.py`, the same way Python's
  `taguru.__version__` already is.
- Golden wire-contract fixtures and a breaking-change CI guard (#301,
  ADR 0005 §9): `tests/fixtures/wire/` pins the current `http_contract:
  1`/`mcp_contract: 1` shapes — thirteen representative HTTP/MCP
  operations, including five #216 evidence-assembly cases (mixed
  lanes, budget-constrained, duplicate-passage suppression, a
  contradiction group, and the communities/rerank degrade) — generated
  from a live server (`tests/http_api/contract.rs`,
  `TAGURU_UPDATE_WIRE_FIXTURES=1 cargo test --test http_api contract`)
  and read identically by Python
  (`sdk/python/tests/unit/test_wire_contract.py`) and TypeScript
  (`sdk/typescript/tests/unit/wire-contract.test.ts`). New
  `sdk/spec/check_contract.py` diffs the committed fixtures against a
  base ref and fails a PR that ships a field removal, a container-shape
  change (array ↔ object), a known enum value disappearing, a newly
  required request field, or a removed operation without a matching
  `HTTP_CONTRACT`/`MCP_CONTRACT` bump in `src/api.rs` — the mechanical
  half of ADR 0005 §4's compatible/breaking table, run in CI's new
  `contract-guard` job. `tests/fixtures/wire/README.md` documents the
  update procedure, including the contract-version judgment call ADR
  0005 §4/§7 already require.

### Changed
- The pre-1.0 compatibility guarantee (`src/llm-protocol.md`
  `## Compatibility`, ADR 0005 §7): **within one `http_contract` (or
  `mcp_contract`) version, nothing breaks**, effective immediately —
  tighter than the previous "shapes may also change between minor
  versions." A `server` minor bump may still add things; a break now
  requires the matching contract-version bump, landing in the same PR
  as this file's own entry and a migration note.
- Nine of TypeScript's closed enum-like string-literal unions in
  `models.ts` widened to accept an unrecognized value (ADR 0005 §5/
  §9.1) — `TieredResolution.tier`/`.kind`, `NearestResolution.kind`,
  `LexicalExplain.kind`, `ResolveRanking.tier`,
  `ResolveExplanation.verdict`/`.expected_kind`,
  `SearchExplanation.verdict`, `GroupImportOutcome.outcome` — via a
  new `Open<T>` helper type, matching Python's already-open plain
  `str` fields. `AliasEntry.namespace` is deliberately left closed: it
  is synthesized client-side (`iterAliases`), never decoded from the
  wire, so a server can never surprise this SDK with a value it didn't
  itself mint.

## [0.5.0] - 2026-07-30

### Added
- New top-level verb `taguru evaluate` (#273, implementing ADR 0004
  §5/§7/§9.1/§11/§12), the execution harness and `evaluation.json`
  skeleton for #215's retrieval-and-citation quality gate over one
  already-populated context — driven entirely over HTTP, like `taguru
  benchmark search`, and calling no answer-generation LLM anywhere on
  this path (asserted by a source-level test, not merely claimed). Per
  case, two independent lanes run with no fusion: the passage lane
  always calls `POST /contexts/{name}/sources/search`; the structural
  lane (only when a case declares `expected_concepts`/
  `expected_labels`/`expected_associations`) resolves coverage cues via
  `/resolve`/`/resolve_label`, then pins each `expected_associations[]`
  entry via `/query` — but only when every position resolves to
  exactly one candidate; zero is `not_found`, two or more is
  `ambiguous`, and neither ever guesses at or fans out over a
  combination. A third, citation lane (#275, ADR 0004 §8) runs whenever
  a case declares `expected_citations[]`, independent of whether the
  passage lane found anything for that case: one
  `POST /contexts/{name}/citations` call per entry (never batched),
  checking that it resolves (`no_source`/`no_paragraph` recorded
  separately), that `section` matches when the eval case declares the
  key (an explicit `null` included), and that `quote`, when declared, is
  a `normalize_entry`-folded substring of the returned text — never a
  match across a paragraph boundary, since `Citation.text` is exactly
  one paragraph. `recall`/`activate`/`explore`/`describe` are
  deliberately never called. Preflights an unreachable server and any
  `expected_sources[]` entry the context does not carry before any case
  runs — `expected_citations[]` is deliberately NOT preflighted, since a
  citation naming a source or paragraph the corpus lacks is exactly the
  failure the citation lane exists to detect. `evaluation.json` records
  lane/plan echoes and per-hit locators (never corpus body text),
  recall@k/MRR/nDCG and concept/label/association coverage (#274/#292),
  citation recall and locator validity as two measurements that are
  never merged into one score (#275; a `quote` mismatch records only the
  user's own declared quote and a match boolean, never the served text),
  latency distributions, a corpus-revision bracket
  (`revision_before`/`revision_after`/`stable`, plus `last_write_epoch`)
  that detects a write landing mid-run, and the resolved (masked —
  scheme/host/port only, never userinfo or a bearer) target. Runs to
  completion on a read-only API key. This build has no `--thresholds`:
  every run is report-only and exits 0 (a stderr line says so);
  configurable thresholds and exit 3 (#276), and `taguru evaluate
  compare` (#277), land as separate follow-up changes on top of this.
- New top-level verb `taguru benchmark search` (#260, implementing ADR
  0003 §11): builds one context per model (`PREFIX::MODEL_ID`) from a
  finished `taguru benchmark extract` results directory's own batch
  files, runs a shared `eval.jsonl` question set against every one of
  them over `POST /contexts/{name}/sources/search`, and writes
  `results/retrieval.json` — per-case/per-model hit counts, lane
  evidence, and model-pair hit-set overlap (empty-result rate, source
  diversity, `(source, paragraph)` Jaccard, mean rank difference),
  gold-data-free and judgment-free by construction like
  `differences.jsonl`. When a case carries `expected_sources` or
  `expected_concepts`, recall@k and MRR are also computed from them —
  the one thing this shares with #215's own quality gate; `eval.jsonl`
  is deliberately the shared dataset format between the two. Corpus
  import is idempotent (a per-source create-or-replace) and refuses to
  overwrite a context this run did not itself create. A server this
  run cannot reach is a hard failure; an older server's response
  missing `plan`/lane fields degrades those fields to `null` without
  failing the case. See `docs/benchmark.html#search` for the full
  schema and metric catalog.
- New top-level verb `taguru benchmark compare` (#257, implementing ADR
  0003 §9.3/§10): reads a finished `taguru benchmark extract` results
  directory — `manifest.json`, `runs/*.jsonl`, and the written
  `cells/**` batches — and derives `measurements.json`/
  `measurements.csv`, calling no model and touching no network. Covers
  latency/token/throughput distributions, attempt state and finish-
  reason rates, document outcome rates, and extraction-shape counts
  (association/alias/question volume, positive/negative weight split,
  distinct subjects/relations, paragraph attribution, relation reuse,
  and batch-writer health checks), each with a machine-readable
  `unit`/`statistic`/`source`/`caveat` embedded in the artifact's own
  `definitions` block. No single score or ranking is possible by
  construction: every per-model/per-cell map is key-ordered
  (`BTreeMap`), a unit test asserts the emitted key set never contains
  `rank`/`score`/`winner`/`best`/`recommended`/`overall`/`delta_vs_*`,
  and `measurements.csv` is one tidy file with `model_id` always a
  data column. Percentiles are nearest-rank, never interpolated. See
  `docs/benchmark.html#compare` for the full metric catalog.
- New top-level verb `taguru benchmark extract` (#256, implementing ADR
  0003 §5/§6/§8/§9.1/§9.2/§10, depending on #262): runs `taguru extract
  --diagnostics-out` across a matrix of models named by a `models.json`
  file, one subprocess per (model, run) cell, every cell over the same
  corpus under the same task settings — a `models.json` entry may
  describe only a provider's identity and capability, never a task
  setting, so the fairness invariant is enforced by construction. Every
  `TAGURU_EXTRACT_*` variable is scrubbed from the child's inherited
  environment and set explicitly per cell (including values left at
  their defaults); each cell gets a fresh `cells/<model_id>/run<NN>/`
  directory so `extract`'s own manifest/checkpoint skip logic can never
  cross-skip between cells, and `--force` is never used. Writes, under
  `--out`: `manifest.json` (run identity, resolved settings, the
  document/chunk dictionary, per-model provider-probe facts, per-cell
  outcomes; version range-accepted like `.ctx` images, since taguru
  both writes and re-reads it on resume), `models.lock.json`
  (`models.json` with defaults folded in, no secrets), and
  `runs/<model_id>.run<NN>.jsonl` per cell (header, document start/end,
  chunk, and attempt records — the diagnostics sidecar's own records
  carried through unmodified plus harness identity, joined by
  `(document_id, chunk_index)` rather than line position). Re-running
  the same `--out` resumes: a cell already recorded `complete` or
  `failed` is skipped outright; an `interrupted` cell is retried into
  its own directory, where `extract`'s own `.extract-manifest.json`/
  `.extract-checkpoints/` resume it at the document/chunk level: a
  changed `models.json`, corpus, or task setting refuses to resume with
  a usage error naming what drifted, rather than silently mixing two
  matrix definitions in one directory. See `docs/benchmark.html` for
  the full schema and `models.json`'s secrets/fairness rules.
- `taguru extract --diagnostics-out`'s JSONL sidecar gains two record
  kinds (#262, ADR 0003 §7): one `kind: "chunk"` record per chunk,
  written before that chunk's first attempt, carrying its
  `chunk_sha256`/`chunk_bytes` and the `paragraph_first`/
  `paragraph_last` range of the server's own canonical paragraph
  numbering that chunk covers (a paragraph-index range, never a byte
  offset — chunking runs on a relabeled document rendering, not the
  original bytes); and one `kind: "document"` record per document
  written, a structured counterpart to the existing human-readable
  summary line (`associations`/`concepts`/`labels`/`questions`/
  `duplicates`/`dropped`/`batch_path`). `AttemptRecord`'s own shape is
  unchanged — existing consumers keep working unmodified by filtering
  on `kind == "attempt"`, the same discriminator the sidecar already
  required. A new `pub(crate) chunk_plan` helper computes this
  provenance in-process, for the benchmark harness (#256) to call
  directly without a subprocess.
- `taguru import` gains `--url URL` (#247, implementing ADR 0002
  §6/§8/§9, depending on #243's shared `src/remote.rs` client):
  pointed at a running server instead of `TAGURU_DATA_DIR`, the input
  is split on batch boundaries only — never mid-batch, reusing the
  exact range `taguru route`'s own cross-shard import splitting
  already computes (`split_batches`, moved from `src/route.rs` into
  `src/ingest.rs` so both callers share it) — and packed into whole
  chunks under a byte budget starting at 4 MiB (half the 8 MiB default
  `TAGURU_MAX_BODY_BYTES`), each POSTed to `/import` in turn. A single
  batch that alone exceeds this fixed client-side budget is a hard
  error naming the source and the one real fix — split that source's
  content upstream of import — since raising the server's cap alone
  cannot help (the budget check happens before the server is ever
  asked), and splitting client-side would reimplement the
  retract-then-apply contract's atomicity boundary outside the
  server. A `413` on a chunk still oversized only because the cap is
  configured lower than assumed halves that chunk (never crossing a
  batch boundary) and resends, halving again on every further `413`
  until the chunk lands or hits a single batch — safe to automate
  since the server refuses a `413` before applying anything.
  `taguru_group`
  records ride after every batch chunk of the run, matching the local
  path's own group-after-every-batch order. `--dry-run` sends every
  chunk as `?dry_run=true` to preview before applying for real. A lost
  connection reports which chunk landed and points at `--dry-run` to
  confirm before resuming — nothing past that point is retried
  automatically; import's retract-then-apply contract already makes
  any resend exact (ADR §8). Combining `--no-embed` with `--url` is a
  usage error: the server's own embedding configuration decides once
  the request lands there. The existing directory-lock refusal (a
  local server already running against the same data directory) gains
  one added line pointing at `taguru import --url` as the way in
  instead. Auth, the target-line print, and the version-skew preflight
  are the same `src/remote.rs` machinery `export --url`/`compact --url`
  use. Without `--url`, behavior is byte-for-byte unchanged (ADR
  §12.2).
- `taguru compact` gains `--url URL [--parallel N]` (#246, implementing
  ADR 0002 §6/§8, depending on #243's shared `src/remote.rs` client):
  pointed at a running server instead of `TAGURU_DATA_DIR`, CONTEXT
  arguments each call their own `POST /contexts/{name}/compact`; with
  none, it calls the server's `POST /maintenance/compact` sweep
  instead — the server picks its own candidates, worst dead ratio
  first, rather than the CLI enumerating every context first.
  `--parallel` parallelizes the per-context HTTP calls the same way it
  parallelizes the local path, reordering the report back to the
  sequential run's output byte for byte; it has no effect on the
  single-request sweep. Every remote, mutating invocation prints its
  target to stderr before sending anything (ADR §5), and a 503 (the
  heavy-op ceiling, or a sweep already in progress) is shown exactly
  as the server reported it, `Retry-After` included when present —
  never retried automatically, since compaction is safe to re-run
  (ADR §8). Auth and the version-skew preflight are the same
  `src/remote.rs` machinery `export --url` uses. Without `--url`,
  behavior is byte-for-byte unchanged (ADR §12.2).
- `taguru export` gains `--url URL` (#245, implementing ADR 0002 §6/§9,
  depending on #243's shared `src/remote.rs` client): pointed at a
  running server instead of `TAGURU_DATA_DIR`, it enumerates `GET
  /contexts` and `GET /groups` (keyset-paged) and fetches each item
  from `GET /contexts/{name}/export` / `GET /groups/{name}/export`,
  writing the exact files a local export would under `--out` — groups
  only on a full export, exactly as offline. Auth rides
  `TAGURU_API_TOKEN` (or the first `name:token` entry of
  `TAGURU_API_TOKENS`), the same variables the server itself reads; no
  `--token` flag is added, and a URL carrying `user:password@` is
  refused (ADR §7). Every run prints the version-skew warning #244
  prepared (`src/remote.rs`'s `warn_on_version_skew`, now wired up)
  and a stderr note that this is **not** a point-in-time snapshot
  across contexts — each context's own stream is internally
  consistent, but contexts are fetched one request at a time; an
  operator needing a whole-server point-in-time snapshot already has
  one in the replication bucket (`TAGURU_REPLICATE_URL`) plus `taguru
  restore`. Without `--url`, behavior is byte-for-byte unchanged
  (ADR §12.2).
- `taguru extract` gains an opt-in `--diagnostics-out FILE` /
  `TAGURU_EXTRACT_DIAGNOSTICS` JSONL sidecar (#200, implementing ADR
  0001 §10) — the follow-up to #188's motivating failure, where a
  malformed-JSON source could not be diagnosed as truncation versus a
  genuine model syntax error versus a thinking-mode empty answer
  because no per-attempt finish/usage metadata survived the run. One
  record per LLM attempt (written incrementally — a killed run keeps
  every record already flushed) carries `source`, `chunk_index`,
  `attempt`, `max_attempts`, `stage` (`"item"` vs the Stage 2
  `"cross_chunk"` correction), the ADR §7 terminal state
  (`stop_valid`/`stop_malformed`/`length_limited`/`empty`/`refusal`/
  `timeout`/`transport`, classified from provider metadata before any
  parsing), `length_limited`, `parse_error`, `validation_issues`,
  `elapsed_seconds`, and a nested `provider_metadata`
  (`finish_reason` as received, `input_tokens`/`output_tokens`/
  `total_tokens` when the backend reports usage) — field names mirror
  `langchain-taguru`'s `AttemptFailed`/`ProviderMetadata` events
  wherever the concept matches, parity-tested against the serialized
  shape on both sides. Four transport-layer retries inside one
  attempt are reported as the single attempt they are, not four.
  Metadata only by default; `TAGURU_EXTRACT_DIAGNOSTICS_RAW_BYTES`
  opts into the model's raw answer text per record, byte-capped at
  capture like `TAGURU_EXTRACT_CORRECTIVE_CONTEXT_BYTES` — chain-of-
  thought is never captured under any setting. The manifest stays
  exactly what it has always been, a skip-index of successes, with no
  diagnostics mixed in. Off by default: without the flag, stdout/
  stderr are unchanged byte for byte.
- `langchain-taguru` (Python) replaces `TaguruIngester`'s silent
  merge-level item drop with lossless JSON repair and path-specific
  corrective retry (#180, implementing ADR 0001 §8 — the Python twin of
  #199's Rust behavior). Validation moves to a lenient walk
  (`interpret_model_output`) that reads the same shape the old
  `ModelOutput.model_validate()` did but collects a path-addressed issue
  for every departure instead of rejecting the whole answer over one
  wrong-typed field; a business-rule-invalid item now earns one targeted
  corrective turn naming its exact JSON path (e.g.
  `associations[0].weight: expected finite non-zero number, got string
  "strong"`) instead of a silent drop, and the source fails outright (no
  `/import` call) if it is still invalid afterward. Two new automatic,
  information-preserving JSON repairs (BOM stripping, unambiguous
  trailing-comma removal) are added on top of the existing fence-
  stripping/widest-braces tolerance. A `length`-terminated answer is
  treated as length-limited even when its content happens to parse
  cleanly — a valid prefix of a cut-off extraction is never imported — and
  a policy refusal (`content_filter`/`refusal`) is now terminal instead of
  spending a corrective turn on it. A dangling-canonical or shadowing
  alias — judgeable only against the full merged name set, never one
  chunk alone — is checked once per document across all chunks, right
  before merge, and spends at most one corrective turn per offending
  chunk the same way. `TaguruIngester(lossy=True)` restores the previous
  drop-and-proceed behavior exactly, reported through
  `IngestOutcome.invalid_dropped`; `IngestOutcome` also gains
  `lossless_repairs` and `correction_attempts`, and `AttemptFailed`/
  `AttemptStarted` gain `stage` (`"item"` vs `"cross_chunk"`) and
  `AttemptFailed` gains `validation_issues`. Validates against the same
  shared fixture corpus `tests/fixtures/model_output/repaired/` the Rust
  twin (#199) uses.
- `langchain-taguru` (TypeScript) ports the same lossless JSON repair and
  path-specific corrective retry to `TaguruIngester` (#181, the TS twin of
  #180/#199). `interpretModelOutput` replaces `coerceOutput`'s
  all-or-nothing scalar coercion with the same lenient, path-addressed
  walk: a wrong-typed or business-rule-invalid item earns one targeted
  corrective turn instead of throwing over the whole answer or being
  silently dropped by `merge()`. BOM stripping and unambiguous
  trailing-comma removal join fence-stripping/widest-braces slicing as
  automatic lossless repairs. A `length`-terminated answer is never
  imported even when it happens to parse, and a policy refusal
  (`content_filter`/`refusal`) is now terminal. `crossOutputIssues` checks
  dangling/shadowing aliases once per document across all chunks, each
  spending at most one corrective turn. `TaguruIngester({ lossy: true })`
  restores the previous drop-and-proceed behavior, reported through
  `IngestOutcome.invalid_dropped`; `IngestOutcome` also gains
  `lossless_repairs` and `correction_attempts`. One deliberate behavior
  change beyond the never-silent-drop default: `parseModelOutput` and
  `TaguruIngester` (lossy or strict) no longer coerce a numeric string or
  boolean into a number for `weight`/`paragraph` — the pydantic-lax-mode
  parity `coerceFloat`/`coerceInt` provided is dropped in favor of the
  Rust producer's stricter, cross-language-consistent parsing (ADR 0001
  §11). Validates against the same shared fixture corpus
  `tests/fixtures/model_output/repaired/` the Rust and Python twins use.
- `add_associations`, `store_passages`, and `POST /import` (including
  MCP's `import` tool) return structured, path-addressed validation
  detail on ingestion refusals (#182, implementing ADR 0001 §8/§11's
  MCP consistency obligation). **Response shape change**: the JSON
  error body gains four additive fields, present only where they apply
  (absent from every success and from every other error) —
  `issues` (up to 20, `{path, kind, expected, actual}` per rejected
  field; `kind` one of `missing`/`type`/`empty`/`too_long`/`range`/
  `over_limit`/`unknown_reference`/`conflict`), `integrity`
  (`"nothing_written"`, or a multi-batch `import` stream's
  `"durable_prefix"` with `durable_batches` naming exactly how many
  earlier batches already landed — never implying any part of the
  REJECTED batch itself landed), and `retryable_after_correction`
  (`true` when a corrected, complete resend can resolve the rejection).
  `add_associations` and `store_passages` now collect every item's
  issues in one pass instead of stopping at the first bad one, so a
  rejection names every offending path at once; both also read a raw
  JSON body now, so a wrong-typed field (e.g. `weight: "strong"`) is
  reported as a path-addressed `invalid_argument` issue instead of a
  generic `malformed_request` — a deliberate, additive shape and
  error-classification change for these two endpoints (existing
  consumers reading only `status`/`code`/`error`/`time` are
  unaffected). Over MCP, a rejected tool call's structured detail rides
  again as `structuredContent` (MCP 2025-06-18+) alongside the
  unchanged prose in `content[0].text`. `taguru import`'s predicted
  alias rejection (`ApplyRefusal::Rejected`) is now a structured
  `AliasRejection` internally; its prose `text()` is byte-for-byte
  unchanged. Tool descriptions and `GET /protocol`'s "Errors and
  limits"/"Ingest loop" sections document the new fields, the `kind`
  vocabulary, the atomicity boundary between `add_associations`/
  `store_passages` and `import`, and the correction discipline
  (preserve every item, correct only the listed paths, resend the
  complete write, never delete-as-repair, add no unsupported fact).
  MCP never retries the extracting LLM itself — correction and
  resubmission are entirely the calling host's responsibility.
- `taguru extract` replaces merge-level silent item drop with
  path-addressed corrective retry (#199, implementing ADR 0001 §8) — a
  business-rule-invalid item (a wrong-typed or zero/non-finite/over-cap
  weight, an empty or oversized name, a dangling or shadowing alias, an
  unknown alias kind, an out-of-range or malformed question) earns one
  targeted corrective turn naming its exact JSON path (e.g.
  `associations[1].weight: expected finite non-zero number, got string
  "strong"`) instead of a silent drop, bounded by the existing
  `TAGURU_EXTRACT_MAX_ATTEMPTS`/`TAGURU_EXTRACT_CORRECTIVE_CONTEXT_BYTES`
  controls. A dangling-canonical or shadowing alias — judgeable only
  against the full merged name set, never one chunk alone — is checked
  once per document, right before merge, and spends at most one
  corrective turn the same way. `--lossy` / `TAGURU_EXTRACT_LOSSY`
  restores the previous drop-and-proceed behavior exactly, and the
  report line marks a lossy run's drops explicitly (`N item(s) dropped
  (--lossy)`) so they are never confused with a policy trim (a
  `--questions` cap overflow, a volunteered question nobody asked for).
  `--lossy` is a manifest compute input like every other extraction
  control (old manifests default to strict correction and keep matching
  all-defaults runs). The shared fixture corpus
  `tests/fixtures/model_output/repaired/` names each (rules, answer,
  issues, corrected) tuple that #180/#181 (the Python/TypeScript twins)
  are expected to validate against identically.
- `taguru extract` puts structured output on the wire and gains an explicit
  output budget with deterministic length escalation (#198, implementing
  ADR 0001 §4.1/§4.2/§7) — `--structured-output` /
  `TAGURU_EXTRACT_STRUCTURED_OUTPUT` selects a rung of the capability
  ladder (`json-schema` sends the canonical `ModelOutput` schema as
  `response_format` with `strict` requested, `json-object` sends JSON
  mode, `auto` probes the endpoint once at startup and keeps the
  strongest rung the answer verifies, falling back to today's bare
  prompted JSON); `--max-output-tokens` /
  `TAGURU_EXTRACT_MAX_OUTPUT_TOKENS` sends `max_tokens` explicitly, and a
  completion that still ends `finish_reason: length` is never re-asked
  under the same limit — the budget escalates once (a neutral resend,
  the truncated answer discarded, its valid-looking prefix never
  imported), then the chunk splits with paragraph labels preserved, then
  the source fails with a named diagnosis. Engaging either control also
  makes policy refusals (`content_filter`) terminal instead of burning a
  corrective turn, and reports a schema-constrained answer that fails
  validation as provider non-conformance on stderr. Both controls are
  manifest compute inputs (changing them re-extracts; old manifests
  still match all-defaults runs). Defaults are unchanged: with neither
  control set, the request body and the whole retry behavior — including
  the truncation-aware "answer SHORTER" correction, now the
  no-budget-control fallback — are byte-for-byte today's.
- The extractors gain a canonical `ModelOutput` JSON Schema (#185) — the
  `{associations, aliases, questions}` shape `taguru extract`'s parser, the
  Python SDK's pydantic model, and the TypeScript SDK's `parseModelOutput()`
  already all accept, hand-written once (never derived from the parser
  types) and exported as `model_output_json_schema()` (Rust, the source of
  truth) and `MODEL_OUTPUT_JSON_SCHEMA` (Python and TypeScript, hand-
  mirrored). All three copies are tested against the same shared
  accept/reject payload fixtures. `TaguruIngester` (Python and TypeScript)
  gains an opt-in `structured_output` flag, default `False`/`false`, that
  asks the chat model for schema-constrained generation via
  `with_structured_output()` / `withStructuredOutput()` instead of parsing
  free text — provider/model dependent, so a chat model that cannot bind
  tools raises immediately at construction rather than per attempt; either
  way the result still goes through the same `ModelOutput` revalidation and
  merge()'s business-rule checks.
- `taguru extract` and `TaguruIngester` (Python and TypeScript) gain
  bounded structured-output controls and a configurable retry strategy
  (#178, #184) — `--fact-budget N` / `fact_budget` asks the model to keep
  a chunk's answer to at most N associations, folded into the system
  prompt; `TAGURU_EXTRACT_MAX_ATTEMPTS` / `max_attempts` raises the total
  attempts at valid JSON per chunk from the default of 2 up to 10 (or
  down to 1, skipping the corrective turn entirely);
  `TAGURU_EXTRACT_CORRECTIVE_CONTEXT_BYTES` / `corrective_context_bytes`
  caps how much of a malformed answer gets replayed back on the next
  attempt (`0` omits it behind a placeholder), default unchanged at
  replaying it in full; and once a provider's own finish reason
  (`"length"`, or Anthropic's `"max_tokens"`; read from
  `AIMessage.response_metadata` in the SDKs) says a bad answer was cut
  off at its output-length cap, the corrective ask itself switches from
  "try again" to "try again shorter," naming the fact budget when one is
  set — the fix for a local model stalling for minutes replaying and
  re-requesting the same oversized malformed answer. Defaults are
  unchanged in every case.
- `TaguruIngester` gains an optional `on_event` progress callback (#177) —
  synchronous, typed events (`document_started`, `chunk_started`,
  `attempt_started`, `attempt_failed`, `chunk_completed`, `import_started`,
  `import_completed`, `embedding_refresh_started`/`completed`/`warning`)
  fire from both `ingest_text` and `aingest_text`, so a caller can show
  live progress and see *why* a corrective attempt fired (parse error,
  provider finish reason, token usage when the model reports them)
  without copying the private extraction helpers. Callback exceptions are
  caught and reported via `warnings.warn` rather than failing the ingest.
- `langchain-taguru` (TypeScript) gains the same optional `on_event`
  progress callback (#201, the TypeScript twin of #177/#183) —
  synchronous, typed events (`document_started`, `chunk_started`,
  `attempt_started`, `attempt_failed`, `chunk_completed`,
  `import_started`, `import_completed`,
  `embedding_refresh_started`/`completed`/`warning`) fire from
  `ingestText`, field-for-field with the Python twin, so a caller can
  show live progress and see *why* a corrective attempt fired (parse
  error, provider finish reason, token usage when the model reports
  them) without copying the private extraction helpers.
  `extractFinishReason` folds into a shared `providerMetadata` reader
  that also reads `usage_metadata`, feeding `AttemptFailed`'s
  `provider_metadata`. Callback exceptions are caught and reported via
  `console.warn` rather than failing the ingest. `events.ts` and its ten
  event shapes are exported from the package index like the Python
  package exports its events.
- `taguru extract` gains durable per-chunk checkpoints, cooperative
  stop, and resume (#179) — a long document no longer loses every chunk
  already extracted when a run is interrupted (Ctrl+C, a preemptible
  instance reclaimed, a later document's panic). `--out` gains a
  `.extract-checkpoints/` directory, one JSON file per document, holding
  every chunk unit landed so far; a rerun over the same `--out` skips
  re-sending them to the model. Each unit is keyed by the hash of its
  own text rather than by chunk index, so the ADR 0001 §7 length
  ladder's split rung — which can divide an oversized chunk differently
  across two runs — still resumes correctly: a completed sub-piece is
  recognized regardless of how either run split around it. Checkpoint
  files carry the same compute-input fingerprint the manifest checks;
  any mismatch invalidates the whole file rather than risking a false
  reuse, and `--force` now discards existing checkpoints too. A
  document's checkpoint file is deleted once its batch lands and kept
  when the document ultimately fails, since the chunks it did complete
  are still good work. `--dry-run` folds a "reusable" count from
  checkpoints into its existing per-document line. Ctrl+C/`SIGTERM` is
  cooperative: the first signal finishes the in-flight chunk, lets it
  checkpoint, and stops before the next chunk (sequential mode) or the
  next document (`--parallel`, whose concurrent dispatch is not
  interrupted mid-flight); the process exits `130` and a rerun resumes
  from the checkpoints. A second signal forces an immediate exit, also
  `130`, for when the graceful path itself is stuck. No new Cargo
  dependency — cooperative stop reuses the `tokio` `signal` feature
  already in the workspace for the server's own shutdown handling.
  Python and TypeScript `TaguruIngester` checkpoint/resume ports are
  tracked as separate follow-up issues; #179 stays open until they
  land.
- `langchain-taguru` (Python) `TaguruIngester` gains durable per-chunk
  checkpoints, cooperative stop, and resume (#211, the Python twin of
  #210's Rust behavior for #179) — an interruption mid-document
  (a killed process, a reclaimed spot instance) no longer loses every
  chunk already extracted for it. A new optional `checkpoint_store`
  constructor argument accepts anything implementing the three-method
  `CheckpointStore` protocol (`load`/`save`/`delete`, keyed by source
  id — the SDK, not the store, owns the fingerprint gate and the
  content-hash unit keying, so a custom backend cannot cause a false
  reuse even in principle); `FilesystemCheckpointStore` is the
  batteries-included default, one JSON file per document under a given
  directory, written atomically (temp file, fsync, rename, parent-dir
  fsync). Each chunk unit is keyed by the hash of its own (labeled)
  text rather than its index, matching the Rust side's #179 amendment
  and leaving room for a future Python split rung to resume correctly
  the same way. The checkpoint fingerprint mirrors the Rust side's
  `CheckpointFingerprint` (content hash, model identity, prompt
  version, and every output-shaping setting) minus `max_attempts`/
  `chunk_bytes` — deliberately, matching Rust: a validated chunk output
  does not depend on retry budget, and a chunk-size change just makes
  today's pieces hash differently, a safe cache miss rather than a
  correctness hazard. `checkpoint_model_id` is required when the chat
  model exposes none of `model`/`model_name`/`model_id`/
  `deployment_name` for the fingerprint to key on — checked at
  construction time, not first use. A reused chunk emits the same
  `ChunkStarted`/`ChunkCompleted` event pair as a fresh one (with
  `llm_calls=0` and a new `ChunkCompleted.reused=True`), and still
  participates in Stage 2 cross-chunk correction exactly like a
  freshly-extracted chunk, replaying its own stored conversation. A
  new `should_stop` argument (a zero-argument callable, or a
  `threading.Event`) to `ingest_text`/`aingest_text`/
  `ingest_documents`/`aingest_documents` stops cooperatively between
  chunks (and between documents); `IngestOutcome` gains `interrupted`
  (true when a stop was honored — not a failure, and bypasses
  `raise_on_error` in the batch APIs) and `chunks_reused`. A
  document's checkpoint is deleted once its batch actually lands in
  `/import` and kept when the document ultimately fails; `dry_run=True`
  records checkpoints (real model calls happen) but never deletes them,
  since no import ever lands. The async twin's store calls run via
  `asyncio.to_thread` so a synchronous backend (a filesystem write, a
  blocking object-storage SDK call) cannot stall the event loop. The
  TypeScript port remains tracked separately; #179 stays open until it
  lands too.
- `langchain-taguru` (TypeScript) `TaguruIngester` gains the same durable
  per-chunk checkpoints, cooperative stop, and resume (#212, the
  TypeScript twin of #211's Python behavior and #210's Rust behavior for
  #179 — the last outstanding port; #179 can now close). Semantics are
  identical to the Python entry above (unit-hash keying, the fingerprint
  gate, atomic writes, delete-on-success/keep-on-failure, `dry_run`
  recording but never deleting); a few fields are TypeScript-idiomatic
  rather than byte-for-byte ports: `CheckpointStore`'s three methods are
  async and exchange `Uint8Array` (`taguru_langchain`'s `bytes` twin);
  `should_stop` accepts a zero-argument function or an `AbortSignal`
  (the JS analogue of `threading.Event`); hashing uses the Web Crypto
  global (`crypto.subtle`) so the module needs no top-level `node:`
  import, and `FilesystemCheckpointStore`'s `node:fs`/`node:path` use is
  behind dynamic imports (the same pattern the core SDK's
  `Context.exportToFile` already uses), which makes
  `FilesystemCheckpointStore.pathFor` async; `checkpoint_model_id` is
  required when the chat model exposes none of `model`/`modelName`/
  `modelId`/`deploymentName`; `ChunkCompleted.reused` is a required
  (not optional) boolean.

### Changed
- **Response-shape change** (#244, implementing ADR 0002 §10): `GET
  /health`'s success body is JSON now — `{"status": "ok", "version":
  "<the server's own version>"}` (`Content-Type: application/json`) —
  instead of the bare text `ok`; `taguru route`'s own `/health` gains
  the same `version` field beside its existing `router`/`shards` keys.
  The `503` failure bodies (`unhealthy`, `maintenance`) are unchanged,
  and `/health` stays auth-exempt. `taguru health` is compatible by
  construction — it judges the status code and prints the body
  without parsing it, so it now prints the JSON line — but anything
  scripted against the literal body `ok` should read the `status`
  field instead. This is the version-discovery half of ADR 0002 §10; the
  `--url` forms of `import`/`export`/`compact` (#245-#247) will read
  the field once per run and print a one-line stderr warning — never
  blocking — when the server's major.minor differs from the CLI's own;
  the shared mechanism lands in `src/remote.rs` now, ready for those
  verbs to call.
- **Behavior change** (#199, ADR 0001 §12.2 — approved by the ADR
  itself, not a later regression): by default, `taguru extract` no
  longer silently drops a business-rule-invalid item while reporting
  the extraction as fully successful. An invalid item now earns a
  corrective turn; if the corrected answer is still invalid, **the
  source fails and no batch file is written** — a run that previously
  wrote a batch quietly missing that one item now reports failure and
  writes nothing for that source instead. Pass `--lossy` /
  `TAGURU_EXTRACT_LOSSY` to keep the previous drop-and-proceed behavior
  exactly.

### Fixed
- **On-disk format change**: `taguru extract`'s and `langchain-taguru`
  (Python)'s chunk checkpoint file names now always carry a
  16-hex-character content-hash suffix, closing a short-source-id
  collision (#227). The flatten step (`/`, `\`, `:` → `__`) is not
  injective — `"a/b"`, `"a:b"`, and `"a__b"` all flattened to the same
  string, and since none was anywhere near the old 120-byte
  hash-suffix threshold, they collided on one checkpoint file and could
  silently share (and overwrite) each other's checkpoint progress.
  `langchain-taguru` (TypeScript) already suffixed unconditionally
  (#226/#212); all three ports now agree. Every source's checkpoint
  file name changes, not just previously-colliding ones; a
  `.extract-checkpoints`/checkpoint-store directory from before this
  fix is not read under the new names and degrades to a one-time cold
  start for any in-flight interrupted document — safe, not a false
  reuse.

## [0.4.0] - 2026-07-20

### Added
- Source metadata and pre-lane search filters (#167) — the two B-1
  entries #148 deferred as a data-model change. Every stored source
  now carries a server-stamped `stored_at` (epoch seconds, stamped
  once as the WAL op is built so replay never re-stamps), an optional
  user-supplied document `date`, and `tags` — accepted by
  `POST /contexts/{name}/sources` (`tags`/`dates` per-source maps;
  MCP: `store_passages`) and the import batch format (riding the
  `passage` line; export writes them back, and import preserves an
  exported `stored_at` so restores don't re-date the corpus), durable
  through the passage WAL, a new S5 snapshot generation (S1–S4 read
  forever), compaction, WAL shipping, and restore-on-start. Passage
  search (`POST /contexts/{name}/sources/search`, `POST
  /sources/search`; MCP: `search_passages`; SDKs:
  `search_passages`/`searchPassages`) takes `tags` (any-of) and a
  half-open `[since, until)` window over each source's `date ??
  stored_at`, resolved to an eligibility set BEFORE the BM25/vector
  lanes run — BM25 statistics stay corpus-global (the filter gates,
  never re-weights), the ANN probe widens until its oversample target
  is met among eligible rows, and absent metadata never matches a
  filter (pinned by tests). The plan gains a per-context
  `filter: {eligible_sources, total_sources}` block,
  `search/explain` gains the same filter params and a `filtered_out`
  verdict, `GET /contexts/{name}/sources` lists metadata back under
  `entries`, and retrieval/semantic cache keys carry the filter on
  both search variants (same query, different filter: never one
  entry).
- Community analysis as an offline derived index (#166) — the
  corpus-overview surface GraphRAG's global search answers and taguru
  had no verb for. `GET /contexts/{name}/communities` detects
  communities on the concept graph server-side (hand-rolled
  deterministic Louvain with a component-split pass, `louvain-cc/1`;
  hierarchical via aggregation; heavy-ops gated) and streams them with
  the revision snapshot the analysis was cut at. `taguru communities`
  — an HTTP client to a running server, like calibrate — turns that
  into an artifact: an ordinary context (default `{name}::communities`)
  holding one summary passage per community, membership and hierarchy
  as associations, and a manifest recording the source revision.
  Summaries come from the extract provider and are incremental by
  content fingerprint: an unchanged graph re-runs with zero LLM calls,
  and only changed communities re-summarize.
  `POST /contexts/{name}/communities/search` (MCP: `search_communities`;
  SDKs: `search_communities`/`searchCommunities`) ranks the summaries
  with the same two-lane passage search — plan, floors and all — and
  answers with an honest staleness verdict (`stale: true` = the source
  graph moved since derivation); a missing artifact is a refusal
  naming the build command, never an empty result. Because the
  artifact is an ordinary context, quotas, retrieval caching (a new
  cache op keyed on the artifact AND the source's current graph
  revision), export/import, groups, and router-mode routing all apply
  unchanged.
- Image supply chain, made verifiable end to end (#138). The release
  pipeline already signed the multi-arch manifest (Sigstore keyless)
  and attached BuildKit SBOM + SLSA provenance since 0.2.0 — but the
  SBOM was vacuous: a scratch image gives the scanner nothing, so two
  releases shipped an SPDX document cataloguing zero crates. The
  binary is now built with `cargo auditable`, which embeds the
  Cargo.lock crate list in the executable — the same attached SBOM
  now carries every crate with its version, and a bare binary is
  auditable outside any container (`cargo audit bin`). A new `verify`
  job gates every release from a consumer's seat — blank runner, no
  registry login, no OIDC — on three checks: the signature binds this
  repository's exact workflow identity (unanchored identity patterns
  match look-alike repos; the docs pin it), the SBOM actually lists
  crates (a ≥100 floor, against the vacuous-SBOM failure that shipped
  silently), and the provenance names this repository's CI run.
  Verification is documented for consumers in SECURITY.md ("Verifying
  a release"), and deploy/README.md now spells out digest pinning —
  a tag pin is a convention, `tag@sha256:…` is a guarantee — with the
  kustomize `digest:` override alongside.
- Hot-reload for the auth table (#134): `TAGURU_API_TOKEN`,
  `TAGURU_API_TOKENS`, and `TAGURU_KEY_SCOPES` — and nothing else —
  now reload on a running server, so key rotation no longer costs the
  restart-outage a single-writer boot implies. Two triggers, one
  swap: SIGHUP (unix; previously the unhandled default disposition
  made SIGHUP *kill* the server), and a ~5s watch on the `--config`
  file when one was given — which is what makes the Kubernetes
  secret-volume flow hands-free (mount the Secret as a file, `kubectl
  apply` a rotation, the kubelet's atomic symlink swap reaches the
  watch; no exec, no signal) and gives non-unix platforms, which have
  no SIGHUP, the same rotation. Reload sources mirror boot precedence
  exactly — a shell-set variable keeps winning over the file at every
  reload (which is also why an env-only deployment reloads as an
  explicit no-op: a live process's environment cannot change).
  Fail closed on every path: an unreadable or malformed source keeps
  the previous table armed with a loud error line, and the one
  transition a reload must never perform — "tokens configured" → "no
  tokens", which would silently reopen the server unauthenticated —
  is refused outright (arming keys on an open dev server stays
  allowed; that direction closes). Every gate reads the ring through
  one `SharedKeyring` handle and resolves authentication AND scope
  from a single per-request snapshot (the bearer gate now stamps the
  resolved `KeyScope` onto the request, `enforce_authorization`
  judges from it keyring-free, and `/mcp` stamps it through to
  dispatched tool calls), so in-flight requests see the old table or
  the new one — never a torn one, and never a removed key falling
  through `scope_of` to the unscoped admin default mid-request.
  OAuth delegations minted from a removed key die with it (the
  per-request `recognizes` check reads the swapped ring); per-key
  rate-limit buckets need no hook (new names start at full capacity,
  removed names' idle buckets fall to the existing prune). Each
  reload leaves one `taguru::audit` line — keys added / removed /
  rotated (same name, new bytes — the k8s case a name diff can't
  see) / rescoped, names only, never token bytes, with an explicit
  "no change" line so a SIGHUP is never silent — plus two counters:
  `taguru_keyring_reloads_total` and the alertable
  `taguru_keyring_reload_refusals_total` ("the rotation you think
  you performed didn't take"). `taguru route` is untouched: the
  router holds no keyring by design.
- Per-context quotas (#136), declared as one JSON env in the
  `TAGURU_KEY_SCOPES` mold — `TAGURU_CONTEXT_QUOTAS='{"name":
  {"storage_bytes": …, "cache_bytes": …}}'`, each field optional but
  never both absent; a broken declaration refuses boot, like broken
  credentials. `storage_bytes` caps the context's whole on-disk family
  (image, both WAL lanes, passages snapshot, sidecars — the same sum
  `taguru_context_disk_bytes` serves, read from the live WAL
  bookkeeping plus the flush-refreshed #137 snapshot, which now stays
  on whenever a storage quota is declared even with the gauges off):
  at or over the ceiling, growth writes refuse with the
  already-documented 507 `storage_full` across every entrance — graph
  batches (associations/aliases, via the one `logged_write`
  chokepoint, gated only when a batch carries growth ops),
  `store_passages`, and `/import`, which stops before the first capped
  batch as a resumable prefix exactly like a spent deadline (dry runs
  stay advisory). Retract, unalias, `DELETE`, and compaction stay open
  at the ceiling — shrinking is how a tenant gets back under, the line
  the passage store's own cap already draws. `cache_bytes` is the
  ceiling side of the pinning floor: no reservation while there is
  slack, but under cache pressure a context past its declared share is
  evicted before any compliant one, so the eviction damage one
  saturating context can inflict on the rest is bounded by its ceiling
  (pinning still wins — a pinned context never enters the sweep).
  Declared ceilings surface as
  `taguru_context_quota_bytes{context,resource="storage"|"cache"}`
  beside the #137 usage families (same knob, same top-N cut), and
  refusals count on `taguru_storage_quota_refusals_total`. Offline
  commands (`taguru import`/`compact`/…) run as the operator, outside
  the policy; a replica refuses writes before any gate and honors only
  the eviction ordering.
- Ratio-triggered auto-compaction for contexts (#135), default on:
  each flusher tick rebuilds at most the one worst context whose dead
  ratio (dead edges / total edges — the bookkeeping the maintenance
  sweep already reads, live for hot contexts, sidecar stats for cold)
  strictly exceeds `TAGURU_AUTO_COMPACT_RATIO` (default 0.5, i.e. dead
  weight outgrew live content — the graph-side restatement of the
  passages store's own self-compaction ratio). The compaction takes a
  permit from the same `TAGURU_MAX_CONCURRENT_HEAVY_OPS` pool manual
  calls contend on (no free slot: the candidate waits for a later
  tick), runs under a 60-second budget so one oversized rebuild cannot
  stall the loop that persists every other context (a context that
  blows the budget is set aside for the process's lifetime with a
  pointer at `POST /maintenance/compact` / offline `taguru compact` —
  retrying a rebuild that cannot finish would burn the budget every
  tick), reuses `compact_context` verbatim (same crash guarantee: the
  fresh image carries the old WAL watermark), leaves the same
  `taguru::audit` "context compacted" line with `trigger="auto"` and
  the measured ratio, and shows on `/metrics` as
  `taguru_auto_compactions_total{outcome}`,
  `taguru_auto_compact_reclaimed_bytes_total`, and
  `taguru_auto_compact_last_success_timestamp_seconds`.
  `TAGURU_AUTO_COMPACT=0` restores manual-only compaction for
  scheduled quiet-window sweeps; replicas never auto-compact (they run
  no flusher — their images belong to the primary).
- Per-context capacity gauges on `/metrics` (#137), behind
  `TAGURU_METRICS_PER_CONTEXT` (default off; `1`/`all` = every
  context, `N ≥ 2` = the top-N by total disk bytes): the
  `taguru_context_*` families — on-disk bytes by file family (image,
  graph WAL, passages snapshot, passages WAL, sidecars), modeled
  resident bytes, the pinned flag, and concept/association/label/
  source counts. Sizes come from a stat sweep at each flush tick,
  `POST /flush`, and boot — never from the scrape, which reads only
  registry state; counts and residency are live for hot contexts and
  the last-saved snapshot for cold ones, the same semantics
  `GET /contexts` serves. The WAL series reuse the existing live
  bookkeeping, so they sum exactly to `taguru_wal_bytes` and friends.
- `taguru calibrate` (#131): measures the semantic-floor bands of a
  running server's embedding model instead of prescribing the manual
  ritual. `--context NAME --probes FILE` (TSV `cue<TAB>expected`
  pairs) drives the resolve/explain machinery: the expected name's own
  gloss cosine feeds the upper band (measured floor-independently),
  the best other semantic candidate a 0.05-floor resolve surfaces
  feeds the lower, and the report prints both distributions, the gap,
  and a suggested `TAGURU_SEMANTIC_FLOOR` mid-gap — `--json` for
  automation, one provider embed per probe (the cue cache covers the
  second call). Probes whose cue lexically resolves — the step humans
  get wrong; the semantic tier never scores them — are excluded
  loudly, each with its own diagnosis; overlapping bands earn a
  warning verdict, never a fabricated number. Auth and URL resolution
  ride the same variables the server reads (`TAGURU_API_TOKEN`/
  `TAGURU_API_TOKENS`, `TAGURU_ADDR`, `--config`), and the run is
  read-only, so a replica serves it.
- `GET /contexts/{name}/embeddings` (#131): the embedding identity in
  one read — the configured provider model beside the (model, width)
  each vector sidecar was actually built with (#133's recorded
  identity, now exposed), plus row counts. What `taguru calibrate`
  stamps its report with, and the state to check after a model switch
  without provoking a search. Read role, replica-safe.
- Execution plans on every search response (#151): recall/query
  (single-context and cross) gain a `plan` object beside
  `total`/`matches` — additive — carrying `contexts`, the list of
  contexts actually consulted in effective order. For the cross
  variants that is the resolved target list (groups expanded, the
  key's grants applied), which the tagged matches alone cannot
  reconstruct when a target comes back empty; it names nothing a
  caller cannot already see through `GET /groups`. The passage-search
  half of #151 is a response-shape change and lives under **Changed**
  below. The MCP `retrieve` tool and both SDKs' composed `retrieve()`
  forward the fallback search's plan as `search_plan` (null/absent
  when no fallback ran).
- Semantic retrieval cache for passage search (#153): with
  `TAGURU_SEMANTIC_CACHE_THRESHOLD` set (off by default), a
  paraphrased `sources/search` (single-context or cross, MCP
  included) can answer from an equivalent earlier query's exact-cache
  entry. Equivalence requires the query-vs-query embedding cosine
  (through the same cue cache the search uses — no extra provider
  calls on the fresh path) to clear the threshold AND a
  negation/number/entity guard to find no mismatch between the two
  query texts, so "does it X" never serves "does it not X", a changed
  number, or a swapped name at high cosine. The tier stores only
  equivalence claims — no payloads, no invalidation machinery: a
  match rewrites the request's exact key to the canonical query's
  params under current revision fingerprints, so every #150 freshness
  guarantee (revision lanes, identity nonce, delete-recreate, replica
  lineage) applies unchanged, and a post-write serve becomes a
  `stale` fall-through that re-canonicalizes the cluster. Outcomes in
  `taguru_semantic_cache_total{outcome=hit|stale|guarded|miss}` plus
  a `taguru_semantic_cache_entries` gauge; semantic serves add
  `similarity` and `matched` to the opt-in search log line. Guard
  blind spots (spelled-out and kanji numerals, sentence-initial
  English entities, entities in unsegmented scripts) are documented
  in `src/registry/semantic_cache.rs` — the threshold is the primary
  filter and the default posture is off. No request or response shape
  changes.
- Exact-match retrieval cache (#150): an identical
  recall/query/passage-search request (single-context and cross
  variants, MCP tool calls included) against an unchanged corpus now
  answers from the stored response bytes without re-running the
  search. Invalidation is the key itself: each entry is keyed on the
  resolved target list plus, per target, the #149 revision lanes that
  surface depends on (recall/query: graph+passages; passage search:
  passages+config) and a per-incarnation identity — read before the
  search runs — so a write simply makes stale entries unreachable
  (delete-recreate and replica lineage switches included), with no
  TTL and no purge hooks. Scoped keys share an entry exactly when
  their grants resolve a request identically. Byte-budgeted LRU:
  `TAGURU_RETRIEVAL_CACHE_BYTES` (default 32 MiB, `0` disables).
  Hit/miss per op lands in `taguru_retrieval_cache_total` with
  entry/byte gauges beside it, while `taguru_searches_total`, the
  passage lane contributions, and per-context usage counters keep
  counting served responses — dashboards read continuously. Cache
  hits emit the opt-in search log line with `cached=true`. No
  request or response shape changes.
- Context revision counters (#149): every directory row (`GET
  /contexts`, `GET /contexts/{name}`, and the MCP
  `list_contexts`/`get_context` pass-throughs) now carries
  `revision: {graph, passages, config}` — applied graph writes, the
  passage log watermark, and config/embedding changes respectively —
  the change token the upcoming retrieval caches key on. Group rows
  gain a `fingerprint` hashing the scope-visible transitive members'
  counters, so a group-level cache invalidates exactly when a
  relevant member changed. Compare for equality only: within one
  process the counters are live and strictly monotonic; across a
  crash a cold context can lag until its first load, and a cache
  that outlives the process must treat a restart (or a
  delete-recreate) as invalidation. Response-shape addition only;
  the `.meta.json` sidecar gains a `revision` field older sidecars
  simply lack (they read as zeros until the first flush).
- Passage search takes a per-request `semantic_floor` (#148): a
  one-call override of the vector lane's cosine floor — request beats
  the context setting beats the server default, the same chain
  resolve's override walks — on `/contexts/{name}/sources/search`,
  cross-context `/sources/search`, and `…/sources/search/explain`
  (the explanation reports the floor it actually ran under). Exposed
  through the MCP tools and both SDKs. It floors only the vector
  lane: BM25-only hits still return, and the fused score stays rank
  arithmetic.
- Embedding tier resilience (#132): the provider now sits behind a
  small circuit breaker — three consecutive failed attempts open it,
  every embedding call then fails fast (the lanes behind it degrade
  exactly as they do today: `sources/search` serves its lexical lane,
  resolve serves lexical candidates or answers the existing
  `embeddings_failed`) instead of each paying the provider timeout,
  and after a 30s cooldown a single probe decides whether to close.
  Breaker state, opens, and short-circuit counts land on `/metrics`
  as `taguru_embedding_breaker_state` /
  `_consecutive_failures` / `_opened_total` / `_short_circuits_total`
  (present only when a provider is configured).

### Changed
- **On-disk format**: the gloss vector sidecar (`{stem}.vectors.bin`)
  now records its vector width beside the model — header `TAGURUV2` →
  `TAGURUV3` (#133). Existing V2 sidecars load exactly as before (the
  width is taken from the rows, which loads now verify are uniform)
  and are stamped to V3 by their next save, so the upgrade costs no
  provider spend; a binary older than this release, however, reads a
  V3 file as corrupt and re-embeds on its next refresh. Loads of
  either header refuse rows that mix widths, and a V3 header
  disagreeing with its rows, the same way they refuse other
  corruption: discard, warn, re-embed — never serve. The passage
  sidecar (`TAGURUP2`) already recorded (model, dim) and is unchanged.
- **Response shape**: `POST /contexts/{name}/sources/search` and cross
  `POST /sources/search` now answer `{plan, hits}` instead of a bare
  hit array (#151) — the hits themselves are unchanged, moved under
  `hits`; `plan.contexts` carries, per context actually searched,
  whether each lane ran (`bm25`/`vector`, mirroring the per-hit
  `lanes` shape), the reason when one was skipped — embeddings off,
  nothing embedded yet, model changed, provider refused, in the same
  prose `sources/search/explain` uses — and the vector lane's
  effective cosine floor when it swept (the override → context
  setting → server default chain, resolved per context). This is what
  makes "did the semantic lane actually run" visible without a
  diagnostic call; a zero-hit page under a skipped lane no longer
  reads as "nothing matched". Breaking for clients that parse the
  search result as an array: both SDKs (`search_passages` /
  `searchPassages` now return the page object with `.hits` and
  `.plan`), the langchain retrievers, the MCP `retrieve` tool, and
  `taguru route`'s shard merge move in lockstep in this release —
  upgrade router and shards together, and pin older SDKs to older
  servers (the pre-1.0 posture `GET /protocol` and this file already
  declare; older Python SDKs fail loudly on the new shape rather than
  mis-reading it). The plan rides inside the cached result bytes, so
  #150 exact hits and #153 semantic serves replay it unchanged — every
  event that could alter a plan (corpus write, vector publish, floor
  change) already moves the cache key.
- The approximate passage index now activates at 10 000 vector rows
  instead of 50 000 (#148). The old threshold sat above the default
  `TAGURU_PASSAGE_VECTOR_LIMIT` (20 000), so no default-config
  deployment could ever reach the index — every semantic sweep was
  the linear scan. Calibrated by benchmark (in the PR): at 10k rows
  the exact sweep costs 6–14 ms of read-fenced CPU per query against
  <1 ms via the index at ~100% measured recall@10, and the lazy
  one-time build (0.6–1.3 s) fits inside a request budget, which the
  7–15 s build at 50k did not reliably do. A compile-time assertion
  pins the threshold at or below the default vector limit, and boot
  says so once when an operator-lowered limit puts the index out of
  reach.
- Embedding provider calls are deadline-aware and stop-signal-aware:
  each attempt's HTTP timeout is the smaller of
  `TAGURU_EMBED_TIMEOUT_SECS` and the request's remaining budget (a
  slow provider is cut at the budget and that request's lane
  degrades, instead of holding the request past its own timeout and
  answering 408 after the work was done), and SIGTERM/SIGINT abandons
  in-flight provider waits, so a graceful drain no longer waits out
  the timeout ladder (up to 180s at the defaults — measured down to
  under a second). The deploy manifests resize accordingly:
  `terminationGracePeriodSeconds` / `stop_grace_period` drop from
  200(s) to 60(s), now sized by the request budget plus the final
  flush.

### Fixed
- A provider changing vector width behind an unchanged model name (a
  `dimensions` setting is a request-time parameter on Titan V2 and
  Matryoshka-style models) no longer produces silently empty semantic
  results in the window before the next refresh (#133). The refresh
  side already detected the change and re-embedded both stores
  wholesale; the serve side now refuses to score across the mismatch
  — every cosine would be `similarity`'s 0.0 width-mismatch sentinel
  — and names it instead: search plans and `sources/search/explain`
  report stored vs current width as a `ran: false` reason (the plan
  previously claimed `ran: true` over that all-zero sweep), and
  `resolve/explain`'s semantic report does the same where it
  previously presented the 0.0 sentinel as a measured cosine and
  prescribed lowering a floor no value could satisfy. `resolve`
  itself keeps folding to empty, exactly like a model change. The
  width-triggered wipe is now counted
  (`taguru_embedding_width_rebuilds_total{store="gloss"|"passages"}`)
  beside its existing warn line, and the Bedrock page's "pick a
  dimension once and never change it" instruction became "detected
  and rebuilt — still pick one width; rebuilds cost provider spend".
- A passage search whose query embedding was refused by the provider
  (a transient failure — the one vector-lane state that recovers with
  no revision bump) is no longer filled into the retrieval caches
  (#151): previously the degraded BM25-only page was cached like any
  other result and kept serving — and could canonicalize semantic-tier
  paraphrases onto itself — until the next unrelated corpus or config
  write, silently outliving the provider's recovery. The degraded page
  is still served (and its plan now confesses the failure); it is just
  never pinned. Stable skip states (embeddings off, nothing embedded,
  model changed) stay cacheable — config changes do move the key.
- Hydration against a LIVE lineage no longer mistakes the writer's own
  progress for rot: a replica (or stateless writer) booting while the
  writer keeps shipping could fetch an object the writer had just
  replaced — newer bytes than the manifest snapshot — and refuse to
  start with "downloaded bytes do not match the manifest". A
  verification mismatch now re-reads the generation's manifest and
  retries against whatever it currently says (a few paced rounds,
  every fetched shape: published files, sidecar meta, log lanes with
  reset series); true rot — bytes disagreeing with a manifest that is
  NOT moving — still refuses exactly as before. Missing bucket objects
  also keep their NotFound kind through the download wrapper, so a
  lane whose old series aged out heals the same way.

### Added
- Kustomize packaging for the Kubernetes manifests (#139):
  `deploy/kustomize/` serves `kubectl apply -k` over the reference
  manifests — a base (the single-writer PVC model) and overlays for
  the stateless, writer+replicas, and sharded-router variants; the
  router overlay is the two-shard fleet worked out (writer shards via
  nameSuffix + selector labels, the route-map as a content-hashed
  generated ConfigMap so a map edit rolls the routers on apply, and
  the front-door Deployment/Service). Kustomize over a Helm chart,
  with the rationale recorded in `deploy/kustomize/README.md`: the
  reference manifests stay the documentation (comments intact,
  consumed verbatim), `apply -k` needs no extra tool, and the retuned
  knobs are patches, not templates. `deploy/kustomize/verify.sh` —
  run by a new CI workflow on every PR touching `deploy/` — keeps the
  in-tree manifest copies byte-identical to the reference files,
  schema-validates every rendered configuration (kubeconform), and
  asserts the base renders equivalent to
  `kubectl apply -f kubernetes.yaml`.
- Router mode (#130): `taguru route` is a stateless scatter-gather
  router over sharded instances — `TAGURU_ROUTE_MAP` names a
  `context = shard-url` map file (optional `* = shard-url` fallback),
  context verbs proxy byte-for-byte to the owning shard, and the
  cross-context searches (`POST /recall`, `/query`,
  `/sources/search`), the directories, and groups span every shard
  with the exact single-instance merge semantics — `after` cursors
  forward verbatim (they anchor on the last match, not on a
  per-instance position), and equivalence with a single instance
  holding the same contexts is pinned by an integration test. Groups
  exist on every shard with member lists projected by the map;
  `/import` splits its batch stream by context and dry-run-preflights
  batch chunks and projected group records alike, so a stream one
  instance would refuse with nothing applied is refused the same way; `POST /mcp` works
  unchanged (bearer re-attached to each dispatched call). Auth is
  pass-through — the router holds no key store (setting
  `TAGURU_API_TOKEN(S)`/`TAGURU_KEY_SCOPES`/`TAGURU_PUBLIC_URL` on it
  refuses to boot), shards keep enforcing keys, scopes, and rate
  limits. Failure honesty: a shard that answers an error fails the
  request whole; an unREACHABLE shard degrades fan-out reads to
  labeled partials — the envelope gains an `unreached` array
  (response-shape note: new optional top-level field, absent when
  every shard answered) — and routed verbs answer the new
  `502 shard_unreachable` error code. Router-shaped `/metrics`
  (`taguru_router_*`). Moving a context is a documented runbook:
  quiesce → export → delete from the old shard through the router →
  map edit + rolling router restart → re-import through the router.
- Read replicas (#129): `serve --replica` / `TAGURU_REPLICA=1` serves
  the replication bucket's lineage read-only and keeps tailing it —
  issue #128's hydration running continuously. Every retrieval verb
  (resolve, describe, recall, query, activate, explore,
  sources/search, the listings and exports) serves from the replica's
  own hydrated copy, so reads scale horizontally with the pool; every
  mutating verb — raw HTTP and the MCP write tools alike — answers
  `403 read_only_replica` naming the writer (`TAGURU_WRITER_URL`,
  plus the bucket's fence holder), and neither SDK retries it. A
  replica never claims a generation and never ships; deletions and
  new contexts propagate; a new writer's generation is followed live,
  no restart. Consistency, stated honestly: per context at that
  context's applied watermark, cross-context skew possible, staleness
  bounded by shipping lag + `TAGURU_REPLICATE_INTERVAL_MS`; a bucket
  outage freezes the replica at its last watermark and it keeps
  serving. `deploy/kubernetes-replicas.yaml` is the read-pool
  manifest.
- Replica lag on `/metrics` (#129): `taguru_replica_applied_seq` vs
  `taguru_replica_shipped_seq` per context and lane,
  `taguru_replica_behind_seconds`, the followed generation, and the
  manifest/poll freshness timestamps — the promotion-time RPO on
  display, which is what the manual promotion runbook (now in the
  architecture docs, rehearsed end-to-end by an integration test)
  reads before flipping a replica's directory into the next writer.
  Availability with a replica pool is promotion time, not restore
  time; what the bucket never received — the deposed writer's
  un-shipped tail — remains the async-replication RPO.
- Boot from the bucket (#128): with `TAGURU_REPLICATE_URL` set, a
  server started on an **empty** data directory materializes itself
  from the bucket's newest complete generation instead of starting
  blank — the volume demotes to a cache of the bucket lineage, and
  recovery becomes "start anywhere". Hydration is lazy and
  priority-ordered: shared files (groups, the grant store, every
  context's sidecar meta) land before boot, pinned contexts hydrate in
  parallel before the port opens, and everything else hydrates on
  first touch or via a background fill; local files whose bytes
  already match the manifest are reused without a download, so warm
  restarts of a cache-mode volume stay cheap. The successor's own
  generation is not marked `complete` until every family has settled
  locally, so a restore can never land on a hollow lineage.
  `deploy/kubernetes-stateless.yaml` is the emptyDir variant this
  enables.
- The takeover guard (#128): starting a writer against a bucket IS the
  takeover/promotion act, so while the bucket's newest generation
  still looks alive — a heartbeat object refreshed every minute, no
  clean-shutdown marker, within a 300s grace — booting a different
  writer against it refuses unless the operator states the intent with
  `serve --take-over` / `TAGURU_TAKEOVER=1`. A cleanly stopped writer
  retires its generation on the way out and never trips the guard; a
  crashed one ages out of it. Ergonomics only: epoch fencing (#127)
  remains the sole arbiter, and a writer past the guard still deposes
  its predecessor cleanly and loudly. The deposed writer's un-shipped
  tail exists only on its own volume — a successor hydrating elsewhere
  serves the lineage without it.
- The `complete` marker now carries a manifest — every shipped file's
  and lane's exact extent (length + CRC-32C), refreshed after each
  batch of uploads. `taguru restore` verifies every downloaded object
  against it (a swapped or rotted object is a refusal, not a quiet
  divergence); pre-manifest buckets keep restoring through the listing
  fallback, unverified as before.
- Continuous replication to object storage (#127): set
  `TAGURU_REPLICATE_URL` (`s3://` / `gs://` / `az://` / `file://`,
  credentials via each cloud's default chain) and a background shipper
  continuously copies every context's complete file family to the
  bucket — both log lanes (the graph WAL and the passage log) tailed
  record-by-record with the same CRC-32C verification replay runs,
  published files (images, meta, sources, passage snapshots, derived
  sidecars, groups, the OAuth grant store, crash markers) whole on
  change. Durability becomes two honest tiers: a local crash still
  loses nothing (unchanged), and losing the machine or volume now
  costs at most the shipping lag — seconds, exported per lane as
  `taguru_replication_lag_records` / `_lag_seconds` in `/metrics`,
  beside upload/error counters and a last-success timestamp. Shipping
  polls; the acknowledge path gains no work, no latency, and no new
  failure modes (a dead bucket degrades replication only).
  `TAGURU_REPLICATE_INTERVAL_MS` (default 1000) is the cadence.
- `taguru restore --out DIR [URL]`: materializes a data directory from
  the bucket's newest complete generation — published files verbatim,
  each log lane reassembled from its shipped segments and re-verified
  record-by-record — refusing gapped segment runs and non-empty
  targets. Verify the result with `taguru inspect`; the derived
  sidecars ride along but remain rebuildable, so a restore tolerates
  their absence.
- Epoch fencing on the replication bucket (#127): each writer claims a
  monotonic generation with a conditional create and ships only into
  its own `gen-N/` namespace, so two live writers behind one URL (a
  botched restore, a doubled deployment) can never interleave one
  lineage. A deposed writer's shipper fail-stops permanently and
  loudly (`taguru_replication_fenced` latches, plus a `taguru::audit`
  line) while its serve path keeps answering from local truth.
  Deliberately no TTL, heartbeats, or automatic failover — the fence
  is lease-compatible (a permanent lease with TTL 0) for any future
  automation layer.

## [0.3.0] - 2026-07-18

### Added
- `TAGURU_EMBED_PARALLEL` (default 1, the prior sequential behavior):
  gloss refresh and passage refresh now dispatch each 128-item
  embedding chunk to the provider on up to `N` worker threads instead
  of one chunk at a time (#65). Both lanes persist whatever subset
  landed even when a later chunk fails, and under parallelism that
  subset is no longer necessarily a prefix of the original order — it's
  whatever completed before the first failure was recorded; the refresh
  still returns the error, so the rows it skipped stay stale for the
  next refresh to retry. Raise to match the provider's rate limit, not
  the machine's core count.
- `TAGURU_MAX_CONCURRENT_HEAVY_OPS` (default 2; `0` disables): one
  shared, non-queuing semaphore around `audit_vocabulary` and
  `compact_context`, over both raw HTTP and MCP dispatch. Once full,
  another heavy call is shed immediately as 503 `overloaded` with
  `Retry-After: 1`, leaving worker capacity available for ordinary
  requests while admitted sweeps run to their individual deadlines.
- Context groups: `/groups` bundles contexts (many-to-many) and may
  nest child groups — a shallow DAG, at most 3 groups tall, cycles
  refused — as the addressing unit cross-context retrieval will
  build on. `GET /groups` (keyset-paged directory), `PUT/GET/PATCH/
  DELETE /groups/{name}`; each row is `{name, description, contexts,
  groups}`, membership updates are deltas (`add_contexts`/
  `remove_contexts`, `add_groups`/`remove_groups`), and the same four
  operations ride MCP as `list_groups`/`create_group`/`update_group`/
  `delete_group`. A group bundles at most 1,000 member contexts and
  1,000 child groups: the delta lists were already capped per request,
  and the RESULT now is too (`over_limit`; removals apply first, so
  one request can trade members within the cap — past it, split into
  nested child groups). Referential integrity is strict: adding a
  member requires the context (`no_context`) or child group
  (`no_group`) to exist, deleting a context or a group drops it from
  every group, and boot reconciles any dangling member — or
  hand-written over-cap set, cycle, or over-deep chain — a crash or an
  edited data directory could leave behind. A group file that reads
  but does not parse keeps its name with empty content, its bytes set
  aside as `{name}.group.corrupt` and a fresh empty record written in
  their place; an UNREADABLE group file refuses the boot outright —
  registering it empty would let the next write silently overwrite
  membership that was never loaded. Nesting refusals answer
  `invalid_argument` (cycle) or
  `over_limit` (depth). Group reads/creates/updates need read/write;
  deletion is admin, like contexts. A context-scoped key sees every
  group row (child names included — labels, not content) but only the
  members its grant allows, and a group write touching any context
  beyond the grant — counted through nested children — is refused
  whole. Each group persists as one `{name}.group` JSON file beside
  the context files; one new error code, `no_group` (404). Groups
  ride export/import: a `taguru_group` record — one JSON line, the
  group's complete truth — travels the same stream batches do and
  restores AFTER every batch of a run as a create-or-replace of the
  whole record, so re-importing is idempotent and the files re-apply
  in any order. The set is validated whole (existence, caps, nesting;
  a child may be a name the same run brings) and a violation refuses
  every group record with the batches already durable; `POST /import`
  answers restored records under a new `groups: [...]` field (absent
  when the stream carried none — the old shape is untouched). A full
  `taguru export` writes each group as `{group}.group.jsonl`; a live
  server serves one at `GET /groups/{name}/export` (a context-scoped
  key exports its grant's slice, exactly the row it can read).
  `taguru inspect` verifies `.group` files too: unreadable or
  unparseable ones fail the check — a boot would refuse, or reset the
  record — and dangling references, over-cap sets, and ill-shaped
  nesting warn with exactly what boot's reconciliation would drop.
  Known limitations this iteration: `taguru compact` leaves group
  files alone (they hold nothing to compact), and a
  `DELETE /groups/{name}` whose unlink fails can resurface the group
  at the next restart (the error message says so).
- `taguru_groups_registered` gauge on `/metrics`.
- Cross-context search: `POST /recall`, `POST /query`, and
  `POST /sources/search` run one search across several contexts at
  once — `contexts: [full names]` beside the usual arguments. Every
  match carries the `context` it came from; recall/query merge on
  |weight| (weights share one scale — evidence mass) and passage hits
  interleave by per-context rank, since passage scores are
  corpus-local. The target list is vetted up front: a name beyond a
  scoped key's grant refuses the request whole (checked before
  existence, so grants cannot probe names), a missing name is
  `no_context`, an empty list is `invalid_argument`, and the list caps
  at the usual 1,000 items. The MCP search tools (`recall`, `query`,
  `search_passages`) take `contexts` as an alternative to `context`.
- The cross-context searches also take `groups: [group names]`, alone
  or beside `contexts`: each group searches every context it reaches,
  nested children included, and overlaps — with `contexts`, between
  groups, or through nesting — dedupe silently, so a context is
  searched once however many ways it was named. Directly named
  contexts lead the merge's tie order in request order; group-resolved
  members follow in name order. A name that is not a group is
  `no_group`, and the list shares the 1,000-item cap. For a scoped
  key, a group resolves to just the members the grant covers — the
  same slice group listings show it — rather than refusing, which
  would leak out-of-grant membership; directly named contexts keep the
  whole-request refusal. The MCP search tools take `groups` beside
  `contexts`.
- SDKs: groups and cross-context search on both clients. A `groups`
  resource (`client.groups`) mirrors `contexts` — `list`/`iter`/`get`/
  `exists`/`create`/`update` (deltas)/`delete`/`export` — and the
  top-level searches ride the client root: `client.recall(cue,
  contexts=…, groups=…)`, `client.query(…)`, `client.search_passages
  (…)` answer `CrossMatchPage`/`CrossPassageHit` rows, each match
  tagged with the `context` it came from. New models `GroupEntry`,
  `GroupPage`, `CrossAssociation`, `CrossMatchPage`, `CrossPassageHit`
  in both languages; surface parity is spec-checked as always.
- `TaguruRetriever` (both LangChain packages) now addresses `contexts`
  and `groups` beside the single `context` (at least one required —
  the field is no longer mandatory alone). Across several contexts the
  graph lane runs per context (concurrently, in the async clients) and
  interleaves by per-context rank, the
  text lane rides the server's cross-context search, and every
  Document's metadata gains a `context` key naming where it came from
  (single-context retrievers too — additive).

- Single-association retraction:
  `POST /contexts/{name}/associations/retract` `{subject, label,
  object}` withdraws ONE association outright — every source's
  contribution to that edge, unsourced weight included — where
  `sources/retract` withdraws a whole document's. The surgical
  correction for a fact that should never have been asserted; a fact
  that is merely contested still wants a negative-weight assertion,
  which preserves the dispute. Names resolve through aliases; the
  answer is `{retracted, attributions_removed}` with
  `retracted: false` for a triple naming no live edge (nothing
  changed, found-nothing honesty like `sources/retract`). The edge row
  stays visible at weight 0 / count 0 until compaction sheds it
  (`activate` already skips it), re-asserting the triple later just
  works, and the write is WAL-staged like every other (write role;
  one `taguru::audit` line, since the triple lives in the body). Rides
  MCP as `retract_association` and the SDKs as
  `Context.retract_association(subject, label, object)` →
  `RetractAssociationOutcome`. On-disk note: the WAL grew a
  `retract_association` op — a binary predating it refuses a log
  holding one as corruption (the documented forward-only WAL posture).
- `GET /protocol` documents the correction split: retract what should
  never have been asserted, contest with negative weight what the
  world disputes.
- MCP parity for the backup verbs: `flush` (admin, answers the flushed
  names), `export_context` (the import batch stream as one text
  block), and `export_group` (the group's `taguru_group` line) ride
  the tool surface, mapping onto `POST /flush` and the export routes
  with their roles intact — an agent can run the documented
  flush-then-export discipline without leaving MCP. Very large
  contexts should still export over plain HTTP or `taguru export`
  offline; the tool descriptions say so.

- Integrity checksums in every on-disk format that holds acknowledged
  data (#59). The context image gains a whole-file CRC-32C footer
  (format v5 → v6), verified before anything else is trusted on load;
  the passage snapshot does the same (`TAGURUS3` → `TAGURUS4`); and
  every WAL record — graph and passages — now carries a `crc` field
  verified on replay. Structural validation alone accepts silent
  corruption that happens to keep the invariants (a flipped byte
  inside a stored name loads, serves, and flushes back as truth);
  the checksums close exactly that gap, and `taguru inspect` now says
  what was *verified* versus merely parsed (image/snapshot generation
  in each ok-line, a NOTE counting pre-checksum WAL records).
  On-disk notes: older images and snapshots keep loading forever,
  unverified, and writing always produces the checksummed formats — so
  after the first flush a DOWNGRADED binary refuses the image as an
  unsupported version (roll back onto a pre-upgrade backup, or through
  export/import). The WAL change is additive in both directions: a
  pre-checksum binary ignores the field, and pre-checksum records
  replay unchecked.
- Torn-import detection (#59): one import batch applies as four
  separately durable steps (retract the source → store the passage →
  add associations → add aliases), each store individually consistent,
  so a crash — or an unrepaired mid-batch refusal — used to leave the
  source half-applied with nothing able to say so. Now a per-source
  batch-open marker (`{stem}.{source-hash}.importing`, the pair named
  in its content) is written before the first step and removed only
  after the last: the server's next boot warns for every surviving
  marker whose context still exists (and removes moot ones), and
  `taguru inspect` reports the same tear with its repair. Both
  documented repairs clear it — re-importing the batch file (offline
  or `POST /import`; retract-then-apply keeps the retry exact) or
  retracting the source. Deleting or recreating the context sweeps its
  markers. Cross-store atomicity is deliberately not attempted:
  per-source idempotency already makes the repair exact, so detection
  was the whole remaining gap.
- Search explainability (#75): every retrieval lane can now say why an
  expected result did not appear, in one read-only call instead of
  orchestrating four endpoints with varied thresholds by hand.
  `POST /contexts/{name}/sources/search/explain` takes `{query, source,
  paragraph?, limit?}` and answers the first verdict that applies —
  `not_stored` (never stored here, or retracted; the store keeps no
  tombstone history to tell which), `paragraph_out_of_range`,
  `no_query_terms`, `no_term_overlap` (both sides' terms rendered AS
  STRINGS, so a 酒蔵-vs-酒造 spelling fork is visible on the table),
  `below_cutoff` (the actual rank, the cutoff score at the requested
  limit, and a `limit_to_reach` VERIFIED by rerunning the real serve
  computation, pool caps included), or `served` — with per-term BM25
  evidence (tf, df, idf, contribution: bit-for-bit the addends search
  summed) and the vector lane's cosine, or the named reason that lane
  never ran (off, no provider, query embedding failed, nothing
  embedded, model changed). `POST /contexts/{name}/resolve/explain`
  and `resolve_label/explain` take `{cue, expected}` plus the same
  one-call overrides resolve honors, and answer `not_in_vocabulary`
  (nearest stored spellings attached, lexical and semantic — the
  register-an-alias repair is one step away), `cue_resolved_exactly`
  (the cue IS another stored spelling; the exact tier answers alone,
  which no floor tweak can fix), `below_floor` (the actual Dice score
  vs the floor in effect — only the fuzzy tier is floor-gated, and
  the verdict honors that), `below_cutoff`, `semantic_not_run` /
  `semantic_below_floor` (whether the fallback tier joined, its gloss
  cosine vs the semantic floor, or which precondition failed), or
  `served`. All three ride MCP as `explain_search` /
  `explain_resolve` / `explain_resolve_label`. No new persistence, no
  new counters; explain shares the live scoring code paths (one term
  walker, one BM25 addend, one fusion/trim), so it cannot disagree
  with the search it explains.
- Match pagination past the 1,000-row cap (#60): `recall`/`query`/
  `unreachable_from` (single- and cross-context) and `explore` used to
  hard-truncate at `limit` (max 1000) with no way to reach whatever
  sat past it — a corpus with 5,000 matches for a cue permanently hid
  4,000 of them from every response. Each now accepts `after`, a
  keyset cursor copied verbatim from the last row of the previous
  page: `{weight, subject, label, object}` for `recall`/`query`/
  `unreachable_from`, the same plus `context` for their cross-context
  forms `POST /recall`/`POST /query` (two different target contexts
  can independently hold an edge at the identical triple, so `context`
  is the tiebreak they can't share on their own), and `{distance,
  subject, label, object}` for `explore`. `total` stays constant
  across pages — it's the population before the cursor and before
  truncation, the same convention `aliases`/`labels`/`/contexts`
  already use — so a client pages until `matches` comes back empty,
  never until `total` changes. The server never mints an opaque
  cursor; the client always derives the next `after` from the last
  item of the page it just received. Rides MCP (`recall`/`query`/
  `explore`/`audit_coverage`) and both SDKs as `MatchCursor`/
  `CrossMatchCursor`/`ExploreCursor`. Wire-visible ordering note:
  these endpoints now always sort their results (by weight or hop
  distance, then lexicographically on `(subject, label, object)` as
  the tiebreak) instead of only sorting when truncation kicked in —
  keyset pagination requires one deterministic order on every page
  whether or not a cursor is present, so a caller relying on the old
  insertion-order tiebreak under the limit will see a different order
  now.
- List filters (#62): `GET /contexts` takes `pinned: bool`;
  `GET /contexts/{name}/sources`, `/labels`, and `/aliases` take
  `prefix: string` — all filtered before `total` is computed,
  consistent with the search endpoints' "total describes the filtered
  population" contract. Chasing this down uncovered a real MCP bug:
  `query_string` silently dropped any boolean argument (`Value::Bool`
  had no case), so `pinned` on `create_context`/`update_context` was
  unreachable over MCP until now.
- MCP passthrough (#62): `compact` (admin), `get_context`, and
  `get_group` — mirroring their HTTP routes exactly — plus a new
  `import` tool (admin) that takes a `stream` (NDJSON, capped at
  32MiB by a constant local to `mcp.rs`, since `taguru-mcp` does not
  link `ingest.rs`) and an optional `dry_run`. Wiring up `stream` also
  fixed a latent MCP transport bug: a tool argument that is already a
  plain string was still being JSON-string-encoded before it reached
  the HTTP body, which escaped the NDJSON's newlines and broke the
  parser.
- `POST /import?dry_run=true` (#62): previews an import batch —
  creates, retractions, dropped passages/questions/associations —
  without writing anything, reusing the real apply path's counting
  logic wherever that is already read-only. Association/alias counts
  are the one place dry-run is necessarily optimistic: a capacity or
  version conflict cannot surface without actually writing, which the
  response and the tool description both say plainly. `taguru_group`
  records go through a separate restore path and are skipped in
  dry-run mode (omitted from the response's `groups` field).
- `retrieve` MCP tool (#62): runs the SDKs' resolve → describe →
  query/activate → cite_passage → search_passages walk server-side in
  one call, so an MCP-only client gets the same one-shot retrieval the
  Python/TypeScript SDKs already had over HTTP. Citations come back as
  `[{source, paragraph, citation}]`, since a JSON object cannot key on
  a `(source, paragraph)` tuple the way the SDKs' in-memory dicts do.
- Rename (#62): `POST /contexts/{name}/rename` and
  `POST /groups/{name}/rename` (admin role, body `{"to": "..."}`),
  plus `rename_context`/`rename_group` on both SDKs and as MCP tools.
  A context rename moves its whole file family and rewrites every
  group naming it; a group rename moves its one file and rewrites
  every OTHER group naming it as a child. Both are crash-safe the same
  way delete is: a durable marker (`.renaming` / `.grouprenaming`) is
  written before anything moves, and a boot that finds one resumes the
  file move AND the group-membership rewrite before the usual
  dangling-reference reconciliation runs — the ordering matters, since
  reconciliation has no notion of a rename in flight and would
  otherwise prune the old name as dangling instead of carrying it to
  the new one. A context rename's `from`/`to` are reserved against a
  concurrent create or another rename; a group rename runs entirely
  under the group table's single write lock instead, so no extra
  reservation is needed there.
- Compaction dead-weight visibility (#60): three counters — live dead
  edges (count fallen to zero), attributions unlinked from every chain
  but not yet reclaimed, and arena slack (bytes behind removed aliases)
  — answer "how much would `compact` reclaim right now" without
  actually running it. Tracked incrementally (retraction, alias
  removal) and seeded once at load by piggybacking on the existing
  attribution/name-table walks, so there is no extra full walk and a
  freshly compacted context starts all three back at zero. Exposed via
  `GET /contexts/{name}` and the directory (new `ContextStats` fields),
  `/metrics` (`taguru_dead_edges`, `taguru_dead_attributions`,
  `taguru_arena_slack_bytes` — server-wide sums; a context name is
  unbounded user data, so no per-context label), `taguru inspect`'s
  stats line (the same three plus the dead ratio), and `taguru
  estimate` (a new "maintenance window" line pricing a compaction's
  transient double footprint).
- `POST /maintenance/compact`: the operational counterpart to the
  visibility above — closes the server to ordinary traffic just long
  enough to drain in-flight requests and rebuild every context whose
  live dead ratio clears an optional `min_dead_ratio` (default: any
  dead weight at all), worst ratio first, then reopens. `/health`
  answers 503 `maintenance` for the duration (distinct from an actual
  fault) and new work is shed early; only one sweep runs at a time; a
  second call while one is running answers 409 rather than queuing.
  Server-wide like `/flush`: a context-scoped key is refused outright.
  Admin-only, via the existing catch-all default rather than a new
  authorization rule.
- `taguru compact --parallel N`: compacts up to `N` contexts at once
  (default 1, the prior sequential behavior), reusing the worker-pool
  pattern boot-time preload already uses. Output is reordered to the
  original argument order before printing, so stdout is byte-for-byte
  identical to `--parallel 1` regardless of `N` or thread scheduling.
- `taguru estimate` now prices passage-related memory — the passage
  store, the BM25 index, and (with `--embedding-dims`) passage vectors
  — into its `TAGURU_CACHE_BYTES` budget; before, `--passage-bytes`
  only ever showed up in the disk section. The paragraph count the
  vector estimate multiplies is capped at the same
  `DEFAULT_PASSAGE_VECTOR_LIMIT` the server enforces per context.
- `taguru extract --parallel N` (or `TAGURU_EXTRACT_PARALLEL`, the flag
  wins when both are set): runs up to `N` of one document's chunk
  completions concurrently instead of one at a time (default 1, the
  prior sequential behavior) (#64). Chunks still merge in their
  original index order, so output is byte-for-byte identical to
  `--parallel 1` regardless of `N` or thread scheduling — only
  wall-clock changes. The first chunk to fail, by index rather than by
  which thread finishes first, still fails the whole document: no
  worker claims a new chunk past the failure once it is recorded, but
  a chunk already claimed and in flight at that moment still runs to
  completion — its result is simply discarded. Parallelism never
  crosses documents — each document's
  relation-label vocabulary feeds the next document's prompt, so
  documents themselves keep extracting one at a time.
- Drift audit (#63): `unsourced weight` — an association's weight left
  over once every named source's contribution is subtracted, the same
  bucket export/re-import round trips already tag with the reserved
  source id `export:unsourced` — now surfaces at three layers instead
  of only inside exported batches. `GET /contexts/{name}` and `taguru
  inspect`'s stats line add `unsourced_edges`/`unsourced_weight`;
  `/metrics` adds `taguru_unsourced_edges`/`taguru_unsourced_weight`
  gauges (server-wide sums, same reasoning as `taguru_dead_edges`).
  `POST /contexts/{name}/drift/audit` (MCP `audit_drift`, Role::Read)
  is the new read-only verb, answering three things at once: edges
  whose unsourced weight clears an optional `unsourced_floor` (default:
  any at all), worst-first and cursor-paginated like
  `unreachable_from`; aliases whose canonical concept or label has
  gone dead (zero live edges); and, opt-in via `include_twins`, the
  same lexical/semantic fork candidates `vocabulary/audit` already
  finds, at the same `dice_floor`/`cosine_floor` defaults (0.6/0.6) —
  one shared implementation, not a second copy. `taguru estimate` is
  unaffected: synthesized associations always carry a generated
  source, so unsourced weight cannot arise there.
- Registering an alias now leaves its own `"aliases registered"`
  `taguru::audit` line (context, concept/label counts, applied count —
  never the spellings themselves), symmetric with the existing one for
  removal. Reconstructing a bad alias's live window — see the new
  "Recovering from a bad alias" note under Running in production — no
  longer depends on the removal side alone.

### Changed
- doc2query `questions` now index into their paragraph's BM25 postings
  (terms and length both — the doc2query move itself), so a
  question-shaped search lands lexically on every server; before, a
  deployment without `TAGURU_EMBED_PASSAGES` stored questions and
  ignored them for retrieval. Passage scores shift only where
  questions are attached. On-disk note: the BM25 sidecar format bumped
  (`TAGURUB1` → `TAGURUB2`, slots carry a question fold for the drift
  digest) — a derived structure, so an old sidecar rebuilds itself on
  the residency's first search, in either upgrade direction; no
  action needed.
- `aliases`/`labels`/`/contexts`'s directory paging no longer
  re-collects and re-sorts the entire namespace on every page request
  (O(n·log n) per page, O(n²·log n) to walk the whole thing) (#60):
  each context now keeps a `BTreeMap`/`BTreeSet` index alongside its
  existing storage, and the server registry does the same for
  `/contexts`, so a page is a true keyset seek — O(log n + k),
  independent of table size, for an unscoped key. A context-scoped
  key's allow-list has no relation to name order, so `/contexts`
  still sorts that (typically small, operator-configured) allow-list
  per request rather than seeking the registry — `aliases`/`labels`
  are unaffected, since they page one context's own namespace, not
  the registry. Cross-context search (`POST /recall`/
  `POST /query`, and cross-context `sources/search`) also no longer
  fans out to its target contexts with a sequential `for` loop: every
  target is now fetched concurrently, bounded by
  `TAGURU_CROSS_SEARCH_CONCURRENCY` (default 4), so one slow or cold
  context no longer blocks every context listed after it. Results and
  `total` are unchanged in both cases — only the cost/wall-clock
  improves.
- Passage vector search grows an approximate nearest-neighbor index
  past 50,000 rows in one context (#60): a hand-rolled IVF index
  (deterministic farthest-point clustering — no RNG, no external ANN
  crate, matching every other binary index in this codebase), built
  lazily on the first search past the threshold and cached for the
  store's lifetime. Below the threshold, and for any call asking for
  every row (`explain_passage_search`'s exact-ranking contract, and any
  deadline too tight to build the index), the full linear sweep still
  runs unchanged — approximation is strictly an optimization here,
  never a behavior callers need to account for.
- Three more scalability improvements (#60): the in-memory cue-
  embedding cache now evicts least-recently-used instead of FIFO;
  boot-time directory scanning parallelizes each context's disk I/O
  (sidecar read plus WAL stats) across a worker pool instead of a
  sequential loop, with results merged into the same sorted map
  regardless of arrival order; and the passage log size `/metrics`
  reports for a cold context is now cached at eviction time instead of
  re-`stat`ed on every scrape.
- `taguru extract`'s retry policy replaces the previous fixed-2-second
  sleep, 2-attempt retry with exponential backoff and full jitter (1s
  base, doubling toward a 30s ceiling; 4 attempts total — 1 initial
  plus 3 retries) (#64). A 429 response's `Retry-After` header, when
  present as delta-seconds (HTTP-date values are not recognized), is
  honored verbatim (clamped to the same 30s ceiling) instead of the
  computed backoff, since the server's own instruction beats a guess;
  other statuses are unaffected. A non-retryable 4xx
  still fails immediately, spending none of the retry budget. The
  final error message now reports how many attempts were made.

### Fixed
- `estimate`'s synthesis walked labels by round (`round % labels`), so
  the number of distinct labels actually materialized in the measured
  context was capped at the round count (`associations / concepts`),
  not at the requested `--labels`. The default shape
  (`concepts = associations / 2`) has exactly 2 rounds, so every
  default-shape run measured a context holding only 2 labels while the
  header printed the planned 50 — and an explicit `--labels N` for a
  label-rich workload was silently capped the same way, with no
  warning. The label index is now offset by the subject index
  (`(round + subject_index) % labels`), so every requested label
  appears from round 0 whenever `concepts >= labels` (every realistic
  shape, including the default); a new warning also fires on the
  residual case where `labels > concepts` and rounds are too few to
  cover them all.
- Gloss embedding refresh now prunes the vectors of concepts and labels
  the graph no longer holds. `refresh_embeddings` extended the loaded
  vector store in place, so a name dropped by compaction kept its row
  in the `.vectors.bin` sidecar forever, and `resolve`, the vocabulary
  audit's twin suggestions, and `explain` kept surfacing it. The
  sidecar is now rebuilt against the live concept and label names each
  refresh, the way the passage refresh already was.

## [0.2.0] - 2026-07-12

### Added
- Machine-readable error codes: every JSON error now carries a stable
  `code` beside the human `error` text —
  `{"status": "error", "code": "<kind>", "error": "...", "time": ...}`.
  The vocabulary (documented in `GET /protocol`): `malformed_request`,
  `invalid_argument`, `over_limit`, `unauthorized`, `forbidden`,
  `no_context`, `no_source`, `no_paragraph`, `unknown_path`,
  `method_not_allowed`, `timeout`, `already_exists`, `conflict`,
  `payload_too_large`, `rate_limited`, `internal`,
  `embeddings_unconfigured`, `embeddings_failed`, `overloaded`,
  `unhealthy`, `storage_full`. Branch on the code (or the status),
  never on message wording. The SDKs surface it as `.code` on every
  error.
- Client SDKs under `sdk/`: `taguru` for Python (sync + async, httpx)
  and TypeScript/JavaScript (fetch, zero dependencies) with one
  identical surface — typed models for every endpoint,
  idempotency-aware retry (`add_associations` never retries after an
  ambiguous transport failure; 429/503 always retry), keyset
  auto-pagination, chunked batch writes, export/import helpers, and a
  `retrieve()` implementation of the protocol's retrieval loop.
  Cross-language parity is machine-checked against
  `sdk/spec/surface.yaml` in CI; integration suites spawn the real
  server binary. Plus `langchain-taguru` for both ecosystems:
  `TaguruRetriever` (graph lane + text lane, RRF-merged, verbatim
  citations) and `TaguruIngester` (the LangChain twin of
  `taguru extract` — same prompt discipline, same merge validation,
  applied via `POST /import`'s per-source replace). The packages
  version in lockstep with the server: each `v*` release tag
  publishes all four to PyPI and npm alongside the crate.
- SDK use-case examples under `examples/langchain/` — RAG QA with
  citations, governed document ingestion (dry-run review → apply →
  per-source replace → retract), and conversational long-term memory
  with correction by negative weight — one directory per use case,
  each as a Python and a TypeScript program mirrored line for line.
  All run offline (a real server binary is spawned per run;
  deterministic fake chat models stand in for the LLM) and the SDK CI
  workflow executes every one of them.
- `taguru export` and `GET /contexts/{name}/export`: every context
  renders as the same JSONL batch stream `taguru import` and
  `POST /import` apply — the portable, version-independent backup.
  Both import entrances now read multi-batch streams (each
  `taguru_batch` header opens the next batch); a multi-batch
  `POST /import` answers `{batches: [...]}` per batch.
- `taguru compact` and `POST /contexts/{name}/compact` (admin):
  rebuild a context's image from live content alone, shedding
  retracted edges, unlinked attributions, and arena slack. Content,
  counts, and paragraph locators survive; the outcome reports the
  shrink.
- `TAGURU_KEY_SCOPES`: per-key authorization — roles
  read ⊂ write ⊂ admin plus optional per-context grants, enforced
  identically over raw HTTP and MCP tool dispatch. Keys the variable
  does not name keep the historical full grant.
- `TAGURU_MAX_CONCURRENT_REQUESTS` (default 256): an in-flight
  ceiling that sheds excess load with 503 + Retry-After before auth
  runs; probes stay exempt. New `taguru_inflight_requests` gauge and
  `taguru_requests_shed_total` counter.
- `GET /live`: unconditional liveness probe. `/health` keeps the
  readiness (write-path) signal; wire orchestrator probes
  accordingly.
- Audit trail: the access log now names the context each request
  addressed, and destructive operations (context delete, source
  retract, alias removal, import batches, compaction) each leave one
  self-contained `taguru::audit` event naming the key and the object.
- Embedding resilience: transient provider failures (transport, 429,
  5xx) retry twice with backoff; `TAGURU_EMBED_TIMEOUT_SECS` makes
  the per-attempt ceiling a knob; a new
  `taguru_embedding_duration_seconds` histogram times every round
  trip; boot warns when the request timeout sits under the provider
  ceiling.
- Load quarantine: a context (or passage store) whose load keeps
  failing answers its remembered refusal for 30s instead of
  re-reading the broken files on every request; restoring the files
  heals it on the next retry.
- Pinned contexts preload in parallel at boot.
- Deployment examples under `deploy/` (Kubernetes, docker-compose)
  matching the documented single-writer model.
- `examples/http_benchmark`: concurrent load against a running server
  — throughput and p50/p95/p99 per phase (seed writes, reads, a 90/10
  mix), the capacity-planning companion to the library benchmark.
- The protocol doc states the compatibility policy: no `/v1` (the
  protocol travels with the server), additive responses parsed
  tolerantly, pre-1.0 shape changes announced here.
- Documentation site at <https://t0k0sh1.github.io/taguru/>: getting
  started, concepts, the import/extract references, per-platform
  deployment guides (Docker Compose, Kubernetes, Amazon Bedrock), the
  internal architecture, and a captured MCP retrieval walkthrough. The
  README slims down to a user-facing overview that points there.

### Fixed
- The protocol document and README now list `/live` among the
  auth-exempt probes — the code always exempted it alongside
  `/health` and `/metrics`; only the docs omitted it.
- A failed `DELETE /contexts/{name}` unlink could leak the context's
  sidecar files forever — or, if `.ctx` itself survived, resurrect
  the context at the next boot. Deletion now writes a durable
  `.deleted` marker first, boot resumes any deletion it finds a marker
  for, and recreating a context clears a stale marker so a failed
  delete followed by a same-name create cannot be undone at the next
  boot.
- Export is now a true fixed point: a context with sourceless weight
  exports a reserved `export:unsourced` batch, and re-exporting the
  restored context (which carries a real attribution to that id) folds
  it back instead of refusing — the round trip export exists for no
  longer breaks on its own output.
- `taguru export` writes each stream atomically (stage + fsync +
  rename), so a crash while refreshing a backup no longer truncates
  the previous good copy.
- `/flush` refuses a context-scoped key (it is server-wide and names
  every flushed context); authorization now wraps the `/mcp` and OAuth
  routes it previously missed; and `@` in a key name is refused at
  boot (it collided with the OAuth-delegation scope fallback).
- A context compaction racing a background flush's stage-then-publish
  window could have the flush win the race and republish
  pre-compaction bytes over the compacted image, silently reverting
  the associations the compaction had just discarded. A per-entry
  generation counter now detects a Hot-to-Hot swap mid-flush and backs
  the stale republish off instead.
- `POST /import`'s multi-batch apply loop, `create`/`update` (a pin
  toggle can also load a context from disk) and `delete` on
  `/contexts/{name}`, and passage lookup/citation/listing on a
  context's first cold load all ran their synchronous, fsync-bearing
  I/O directly on the async runtime with no `block_in_place` — a large
  import alone could stall it for seconds, delaying every other
  in-flight request. All now wrap their blocking calls, matching the
  rest of the write and passage-search paths.
- A non-numeric component in an embedding provider's response silently
  became `0.0` instead of refusing the response like every other
  malformed shape (missing vector, wrong width, bad index) — a
  corrupted vector could then rank as a plausible neighbor in
  similarity search. It now refuses and names the offending index.
- `activate`'s decay and every `dice_floor` entry point
  (`resolve_with_floor`, `set_dice_floor`,
  `similar_concepts`/`similar_labels`) clamped into `[0, 1]` with a
  bare `.clamp`, which passes a NaN input straight through instead of
  clamping it — flipping some fail-closed filters open. Each now maps
  NaN onto the safe extreme instead.

### Changed
- **Response shape** (pre-1.0 break): `POST /import` now answers
  `{batches: [...]}` for a single-batch body too (was: that batch's
  bare outcome) — one shape for every import, no client-side
  branching on stream length.
- A request body over `TAGURU_MAX_BODY_BYTES` now answers 413 in the
  same JSON error shape as every other axis (was: axum's plain-text
  rejection).
- `add_associations`' partial-write arm keeps the capacity/conflict
  status split (507 vs 409) every other batch write reports —
  previously it answered 507 unconditionally. Unobservable today
  (association writes only fail on capacity), pinned for uniformity.
- **Response shapes** (pre-1.0 break): `GET /contexts/{name}/labels`,
  `.../aliases`, and `.../sources` now page like the directory —
  `?limit=1000&after=...` in, `{total, ...}` out. The alias cursor
  spans both namespaces (`after=concept:<alias>` or `label:<alias>`).
  MCP tool schemas carry the same parameters.
- Embedding failures no longer embed the provider URL in client-facing
  502 bodies; messages name the status code or transport error kind.
- Boot warns when listening beyond loopback with the per-key rate
  limit off.

### Security
- The OAuth grant store (`oauth.json`) is created owner-only (0600) at
  open time — born with the mode, not chmod'd after, so no readable
  window exists between create and the secret write.
- The OAuth consent page carries `X-Frame-Options: DENY`, a
  locked-down `Content-Security-Policy`, and
  `Referrer-Policy: no-referrer`.
- Dynamic client registration accepted a `redirect_uri` by
  string-prefix-matching `"https://"`, so
  `https://trusted-app.example.com@evil.attacker.com/callback`
  registered without error — the host an approved code actually
  reaches is the attacker's domain after the `@`, not the
  trusted-looking name before it. Registration now parses the URI
  structurally and refuses any userinfo component outright.

## [0.1.0] - 2026-07-05

Initial release: the association-graph library (flat-buffer images,
WAL-backed durability), the HTTP server (auth, rate limits, metrics,
OTLP tracing, OAuth for remote MCP), the MCP stdio bridge, and the
offline tooling (`import`, `extract`, `inspect`, `estimate`).
Published to crates.io and GHCR.

[Unreleased]: https://github.com/t0k0sh1/taguru/compare/v0.14.1...HEAD
[0.14.1]: https://github.com/t0k0sh1/taguru/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/t0k0sh1/taguru/compare/v0.13.1...v0.14.0
[0.13.1]: https://github.com/t0k0sh1/taguru/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/t0k0sh1/taguru/compare/v0.12.1...v0.13.0
[0.12.1]: https://github.com/t0k0sh1/taguru/compare/v0.12.0...v0.12.1
[0.12.0]: https://github.com/t0k0sh1/taguru/compare/v0.11.2...v0.12.0
[0.11.2]: https://github.com/t0k0sh1/taguru/compare/v0.11.1...v0.11.2
[0.11.1]: https://github.com/t0k0sh1/taguru/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/t0k0sh1/taguru/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/t0k0sh1/taguru/compare/v0.9.7...v0.10.0
[0.9.7]: https://github.com/t0k0sh1/taguru/compare/v0.9.6...v0.9.7
[0.9.6]: https://github.com/t0k0sh1/taguru/compare/v0.9.5...v0.9.6
[0.9.5]: https://github.com/t0k0sh1/taguru/compare/v0.9.4...v0.9.5
[0.9.4]: https://github.com/t0k0sh1/taguru/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/t0k0sh1/taguru/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/t0k0sh1/taguru/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/t0k0sh1/taguru/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/t0k0sh1/taguru/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/t0k0sh1/taguru/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/t0k0sh1/taguru/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/t0k0sh1/taguru/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/t0k0sh1/taguru/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/t0k0sh1/taguru/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/t0k0sh1/taguru/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/t0k0sh1/taguru/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/t0k0sh1/taguru/releases/tag/v0.1.0
