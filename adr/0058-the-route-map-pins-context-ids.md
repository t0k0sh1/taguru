# 0058. The route map pins context ids beside its name lines

- **Status**: Accepted
- **Date**: 2026-11-29
- **Issue**: #1108 (the last item under #958)
- **Related**: ADR 0045 (id apart from name), ADR 0047 (groups and
  cross-context search by id), ADR 0048 (grants and quotas by id)
- **Supersedes**: ADR 0047 §6 in part (the route map stays name-keyed),
  ADR 0048 §8 in part (the name-keyed route map is out of scope) /
  **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

#958 split every context identifier from its display name, but the router's
route map (`TAGURU_ROUTE_MAP`) stayed keyed by name. ADR 0047 §6 and ADR 0048
§8 left it out of scope. A name line decides only where a NEW context lands
(the `POST /contexts` body, an import header's `create.name`). A context that
exists is named by id, so the router found its shard by probing every shard
with `GET /contexts/{id}`. That left three gaps:

- Moving a context meant re-pointing its name's line, which moves every context
  created under that name, and only works while the export's `create.name`
  still matches.
- Of two shards listing the same id (a move left half-done), the router kept
  the copy on the shard the row's *name* routes to. A rename during the move
  flipped which copy won.
- Every first touch of an id cost one probe per shard, even when the operator
  knew where it lived.

## 2. Decision

1. **Two kinds of line, told apart by the key.** A key that is a canonical
   context id (a lowercase, hyphenated UUID, the same test the
   `/contexts/{id}` path applies) is an *id line*: it says which shard holds
   that context. `*` is the fallback, as before. Any other key is a *name
   line*: it says where a context created under that name lands. A key the
   UUID parser reads in any other spelling (uppercase, unhyphenated, braced,
   `urn:uuid:`) is refused with the canonical spelling, never taken as a
   name, because a name line would silently never match the id it spells. A
   display name in a UUID's shape therefore cannot have a name line; `*` still
   routes it. The same id twice, or the same name twice, is refused. An id line
   and a name line never clash.
2. **An id line is a hint, not the truth.**
   - It seeds the router's owner cache. Reads and proxied verbs go straight to
     its shard with no probe. If that shard answers 404 or 409 for the id, or
     cannot be reached, the entry is forgotten exactly as a probed one is. That
     one request carries the shard's own answer, and the next request probes.
     A wrong line costs one 404, not an outage until the map is fixed.
   - Writes that place data by the verdict (`/import` batches, schema records
     and group members, and group writes) probe the shards as before. If one
     shard holds the id while its line names another, the write is refused
     with `409 conflict`, naming both shards, and nothing is applied.
     Otherwise the write would pick one side of a half-done move silently.
3. **Where an import of an unheld id lands.** For an id no shard holds, the
   order is: its id line's shard, then the shard its `create.name` routes to,
   then `*`. Moving a context is now: quiesce, export, DELETE through the
   router, point the id's line at the new shard, reload, re-import.
4. **Which listed copy of a stray wins.** When two shards list the same id in
   `GET /contexts`, the row comes from the shard its id line names, or else
   from the shard its name would route to (the previous rule).
5. **No change to the wire.** Requests and responses are unchanged. The boot
   and reload log lines count `ids` and `names` in place of `contexts`.

## 3. Consequences

- Existing maps keep working unchanged: every line in them is a name line.
  There are two exceptions, and they behave differently:
  - A line keyed by a display name that is a UUID in a non-canonical spelling
    (uppercase, unhyphenated, braced, `urn:uuid:`) is refused at boot or
    reload, and the error names the canonical spelling. The old map keeps
    serving after a refused reload.
  - A line keyed by a display name that is a canonical UUID is NOT refused. It
    now parses as an id line, so it no longer routes creates of that name:
    those fall to `*`, or are refused as unrouted when there is no `*`.
    Nothing at boot flags it, so an operator with such a name must check the
    map by hand.
- Operators who pin ids pay no probe for those contexts. A stale pin heals
  after one 404 on reads, but blocks imports and group writes for that id
  until the map or the stray is fixed. Those writes are the ones where
  guessing would misplace data.
- The router still learns everything else by probing. The map is not a
  registry of every context, and an unpinned id behaves exactly as before.
