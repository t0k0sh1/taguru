<p align="center">
  <img src="docs/logo.png" alt="Taguru — an association graph with threads being pulled from it" width="220">
</p>

# Taguru

Long-term semantic memory for LLMs that recalls the way a thread is
pulled in hand over hand (手繰る, *taguru*). Knowledge accumulates as
(subject, relation label, object, signed weight, source) associations,
and retrieval is **structural** first: the cue is not what a question
looks like but what it is *about* — the 糸口, the end of the thread —
and the graph is walked from there to draw the knowledge out. Original
passages ride alongside as the text lane, searched per paragraph by
BM25 fused with optional paragraph embeddings — similarity serves as
one lane of evidence there, never as the primary retrieval mechanism,
and every hit says which lane found it.

The intended client is an LLM. Everything that needs language
understanding — decomposing segments into facts, choosing a `context`,
recomposing results into prose — is the client's job; this server only
stores and walks structure. The server distributes the complete
playbook for clients itself: `GET /protocol` (the content of
[src/llm-protocol.md](src/llm-protocol.md)).

**Documentation: <https://t0k0sh1.github.io/taguru/>** — getting
started, concepts, `context` & `group` modeling, the optional [`context`
schema](https://t0k0sh1.github.io/taguru/schema.html), the
import/extract/evaluate/evidence-assembly references, deployment
guides (Docker Compose, Kubernetes, AWS, Azure, Amazon Bedrock), a
compatibility and local-RAG troubleshooting guide, the internal
architecture, and a walkthrough of an LLM retrieving over MCP.

## Install

```sh
cargo install taguru        # the server (`taguru`) and the MCP bridge (`taguru-mcp`)

# from source
git clone https://github.com/t0k0sh1/taguru && cd taguru
cargo run --release

# Docker (linux/amd64 + linux/arm64)
docker run -d --name taguru \
  -p 127.0.0.1:8248:8248 \
  -v taguru-data:/data \
  ghcr.io/t0k0sh1/taguru:latest
```

## Try it in 30 seconds

```sh
taguru   # listens on 127.0.0.1:8248, data in ./data

# create a context (the response's `id` addresses every /contexts/{id}/… path)
CTX=$(curl -sX POST localhost:8248/contexts -H 'Content-Type: application/json' \
  -d '{"name":"sake","description":"青嶺酒造という架空の酒蔵の知識"}' | jq -r .result.id)

# store one association
curl -X POST localhost:8248/contexts/$CTX/associations -H 'Content-Type: application/json' \
  -d '[{"subject":"青嶺酒造","label":"代表銘柄","object":"青嶺","weight":1.0,"source_id":"第1段落"}]'

# pull the thread
curl -X POST localhost:8248/contexts/$CTX/activate -H 'Content-Type: application/json' \
  -d '{"origins":["青嶺酒造"]}'
```

Names are labels, not keys: they are not unique and can be renamed, so every
call, CLI `--context`, and MCP `context_id` takes the id. Only remember the
name? `taguru contexts --name sake` prints the matching `ID<TAB>NAME` lines
(or filter `GET /contexts` / MCP `list_contexts` on `name`).

`contexts` can be bundled into **`groups`** (`POST /groups` answers the new
row and its `id`, which every `/groups/{id}` path, `group_ids` list, and MCP
`group_id` takes; nesting allowed; `taguru groups --name NAME` looks a group's
id up by name, like `taguru contexts`),
and the searches — `POST /recall`, `POST /query`,
`POST /sources/search` — take `context_ids` / `group_ids` lists to run one
search across several `contexts` at once, every match tagged with the
`context_id` and display `context_name` it came from. Every search response also carries a `plan`:
which `contexts` were actually searched and — for passage search — which
lanes ran there and why not when one was skipped, with the effective
cosine floor. Deep dives (`activate`, `explore`, and `paths` — every
simple path between two concepts, shortest first, each hop carrying
its citations, for "how are these two related?") stay per-`context`:
search across, then pull the thread where it answered. How to draw
those boundaries for real documents — which parts of a paper or a
codebase become `contexts`, and which become `groups` — is the [modeling
guide](https://t0k0sh1.github.io/taguru/modeling.html). A `context` can
optionally declare a [schema](https://t0k0sh1.github.io/taguru/schema.html)
— a closed set of entity types and domain/range constraints on
relation labels — and enforce it on writes in `warn` or `strict` mode;
`off` (the default) leaves a schema-free `context` byte-identical to
before the feature existed.

For clients that mirror or index a `context` — a local cache, an
external search index, a recomputation trigger — `GET
/contexts/{id}/changes` is a polling **change feed**: content-change
events after an opaque cursor (one event per write call, a bulk import
is one event), with an honest `410 stale_cursor` when the position is
gone (restart, or further behind than the bounded feed retains) —
resync fully, then tail again.

Sources carry **metadata**: a server-stamped `stored_at`, an optional
user-supplied segment `date`, and `tags` — accepted at store and
import time, listed back by `GET /contexts/{id}/sources`, and
filterable at search time: passage search takes `tags` (any-of) and a
half-open `since`/`until` window (epoch seconds, over `date ??
stored_at`), applied *before* the retrieval lanes run, so "only
segments tagged X from the last year" is a server-side eligibility
set, not client-side post-filtering that silently starves `limit`.

The same `since`/`until` window works on the **graph lanes** —
`recall`, `query`, `explore`, and `activate`, one `context` at a time
(ADR 0011): an association is visible iff at least one in-window
source attests it, with its weight and citations re-derived from the
in-window attributions alone, and the walks neither report nor bridge
through out-of-window edges. `until` alone reads *as-of* — "the
knowledge available by then" — so a fact superseded later still
answers for the year it was asserted. An association's temporal
position is its sources' assertion time; there is no stored end time,
and a source that never stored a passage has no metadata, so no
window can see its facts — date your sources and the graph gains a
time axis with no migration at all.

For corpus-overview questions ("what are the main themes here?") there
is a third lane: `taguru communities` detects communities on the
association graph server-side and derives an artifact of LLM summaries
— an ordinary `context`, incremental by content fingerprint, so an
unchanged graph re-runs without a single LLM call — and
`POST /contexts/{id}/communities/search` (MCP: `search_communities`)
ranks those summaries with an honest staleness verdict when the graph
has moved on since.

Long-lived `contexts` accumulate spelling-twin concepts, conflicting
facts, and assertions the corpus has moved past;
`POST /contexts/{id}/consolidation/audit` (MCP:
`audit_consolidation`, ADR 0012) surfaces them as **candidates, never
verdicts** — merge pairs corroborated by shared live structure,
multi-object facts ranked by how one-object their label usually is
(rows dated by assertion time), sign-contested edges with both sides'
sources, and facts trailing their own subject's newest assertion.
`taguru consolidation` is the judging half, communities-patterned:
each candidate carries a fingerprint over its own evidence, judgments
(dismissals included) are stored in a derived `context` (its id derived
from the source's, so a rename never detaches it) keyed by that
fingerprint, and a re-run over an unchanged graph makes zero LLM
calls. Applying an accepted proposal is always an ordinary write — an
alias, a retraction, a negative-weight assertion, or a re-import —
never an automatic change.

Handing retrieved evidence to an external answer model with a bounded
context window? [`POST /contexts/{id}/evidence`](https://t0k0sh1.github.io/taguru/evidence.html)
(MCP: `assemble_evidence`) is opt-in evidence assembly: it runs the same
graph/passage/community fan-out as the composed retrieval loop, then
ranks (reciprocal-rank fusion, never comparing raw graph/BM25/vector
scores against each other), deduplicates, and greedily selects a
package under an explicit byte/token/item budget — corroborating and
contradicting evidence both preserved intentionally, never silently
collapsed to a majority view. No reranker provider is required or
configured by default; the deterministic ordering is the whole
feature in that configuration, and every existing endpoint's behavior
is unchanged whether or not you ever call it.
[`taguru evaluate --assembly`](https://t0k0sh1.github.io/taguru/evidence.html#equal-budget)
proves this against fixed-limit retrieval at the same context-window
budget — citation recall, source diversity, and reranker degrade rate,
never a subjective demo.

For the endpoint list and the ingest/retrieval discipline, ask the
running server: `GET /protocol`. A guided tour is
[Getting started](https://t0k0sh1.github.io/taguru/getting-started.html).

Six entrances, depending on what you're building:

| What you want | Start here |
|---|---|
| An LLM agent that ingests and retrieves for itself | [MCP](#using-it-from-an-llm-agent-mcp), below |
| Your own code, over HTTP or the Python/TypeScript SDKs | [Getting started](https://t0k0sh1.github.io/taguru/getting-started.html), then [SDKs and examples](#sdks-and-examples) |
| A pile of documents, loaded all at once | [Loading knowledge in bulk](#loading-knowledge-in-bulk), below |
| A fixed, fully local RAG corpus built with LangChain and Ollama | [Local RAG walkthrough](https://t0k0sh1.github.io/taguru/local-rag-walkthrough.html) |
| A budgeted, deduplicated evidence package for an external answer model | [Budgeted evidence assembly](https://t0k0sh1.github.io/taguru/evidence.html) |
| Whether a config change improved or regressed retrieval over your own corpus | [Retrieval & citation quality gate](https://t0k0sh1.github.io/taguru/evaluate.html) |

## Using it from an LLM agent (MCP)

`taguru-mcp` is an MCP stdio bridge to a running HTTP server. Agents
(Claude Code / Claude Desktop, and so on) ingest and retrieve through
it — decomposing segments into facts and composing answers out of
results is the agent's job, and the discipline rides along
automatically as the tool definitions and the MCP instructions (the
content of `/protocol`).

```sh
claude mcp add taguru -e TAGURU_URL=http://127.0.0.1:8248 -- taguru-mcp
```

With that in place, requests like "ingest the segments in this folder
into the sake `context`" or "tell me what you know about 青嶺酒造, with
sources" just work, as the loop directory pick → resolve →
describe/query/activate → passage lookup → cited answer. A real
round trip, request by request, is traced in the
[walkthrough](https://t0k0sh1.github.io/taguru/mcp-rag-walkthrough.html).

`taguru-mcp` also honors `TAGURU_MCP_TIMEOUT_SECS` (per-request budget
against the server, default 75 — raise it for a slow local model),
`TAGURU_MCP_MAX_LINE_BYTES` (stdio frame cap), and
`TAGURU_MCP_MAX_CONCURRENT_TOOLS` (simultaneously in-flight tool
calls, default 8).

The same tools are also served remotely: `POST /mcp` speaks the MCP
Streamable HTTP transport (stateless profile — plain JSON responses,
no session to manage), behind the same bearer token as the rest of the
API. Any remote-capable MCP client connects with just a URL:

```sh
claude mcp add --transport http taguru https://your-host/mcp \
  --header "Authorization: Bearer $TAGURU_API_TOKEN"
# Claude API: mcp_servers = [{type: "url", url: "https://your-host/mcp",
#                             name: "taguru", authorization_token: "…"}]
```

On the server side, `TAGURU_MCP_MAX_RESULT_BYTES` (default 8 MiB) caps
how much of one tool's result `POST /mcp` will buffer — past it the
call fails naming the export escape hatches instead of buffering
forever.

claude.ai custom connectors (web and mobile) authenticate with OAuth
instead of a pasted header: set `TAGURU_PUBLIC_URL`, point the
connector at `https://your-host/mcp`, and approve the consent page by
pasting one of your API keys — the connection then acts as that key.
Discovery, dynamic registration, and PKCE are built in; no external
identity provider is involved.

Expose it beyond localhost only behind TLS (a reverse proxy, as with
the rest of the API), and remember a token is the whole credential —
whoever holds one holds the memory. Mint one named key per client
(`TAGURU_API_TOKENS`) so a leak is one revocation, not a rotation of
everything.

Running the agent or the embeddings on Amazon Bedrock? See the
[Bedrock guide](https://t0k0sh1.github.io/taguru/bedrock.html): the
Converse hosting pattern for taguru-mcp, an InvokeModel embedding
proxy, floor calibration, and the access-gate diagnosis commands.

## Loading knowledge in bulk

Initial loads and migrations skip HTTP entirely: `taguru import
FILE|DIR...` applies JSONL source files straight to `TAGURU_DATA_DIR`
through the same WAL-staged write path the server uses. One source
file states one **source**'s complete truth — import retracts the
source, then applies its file — so re-importing is idempotent and a
revised file replaces cleanly instead of double-counting weights.

```jsonl
{"type": "source", "id": "docs/aomine.md", "context_id": "cef2e28b-43f0-4b6c-8201-abab0785399f", "create": {"name": "sake", "description": "酒蔵の知識"}}
{"passage": "青嶺酒造は1907年創業。杜氏は高瀬。"}
{"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 2.0}
{"alias": "Aomine Brewery", "canonical": "青嶺酒造", "kind": "concept"}
```

A **running** server takes the same contract at `POST /import` (one
request = one source file or source stream, same validation, same
replace-a-source semantics), so live systems bulk-load without a
downtime window. `taguru import --url URL FILE|DIR...` is the
shortcut ([ADR 0002](adr/0002-remote-cli-access.md) §9): the input is
split into requests of whole source files under the server's body cap
automatically (never mid-source), a 413 halves the offending request
and resends, and `--dry-run` previews every request first:

```sh
taguru import --url "$TAGURU_URL" backups/
```

`curl`/`POST /import` still works directly when a single file and
finer control over the request are enough:

```sh
curl -X POST localhost:8248/import -H 'Authorization: Bearer <key>' \
  --data-binary @docs-aomine.jsonl   # --data-binary: -d strips the newlines
```

Where do source files come from? Any pipeline that speaks the format —
or the packaged producer: `taguru extract` reads `.md`/`.txt`
segments and has any OpenAI-compatible chat model decompose each into
associations under the /protocol discipline. Each becomes one source
file, ready for either import entrance:

```sh
TAGURU_EXTRACT_URL=https://api.openai.com/v1/chat/completions \
TAGURU_EXTRACT_MODEL=gpt-4.1 TAGURU_EXTRACT_API_KEY=$KEY \
taguru extract --context cef2e28b-43f0-4b6c-8201-abab0785399f --name sake \
  --description "酒蔵の知識" --out sources/ docs/
taguru import sources/
```

The server never holds model credentials; `TAGURU_EXTRACT_*` lives in
the offline producer's environment only, and local or bridged models
(Ollama, LiteLLM in front of Bedrock) work the same way.

`taguru extract` reads `.md`/`.txt` only. For PDF, HTML, DOCX, PPTX, XLSX,
PNG/JPEG images and scanned PDFs (through an OCR adapter, Tesseract or your
own, which you pass to `PdfConnector` and to an `ImageConnector` you add to
the connector list yourself, since the default list reads no images — see
[OCR](https://t0k0sh1.github.io/taguru/connectors.html#ocr)), or objects in cloud storage (S3-compatible, GCS, Azure Blob), the Python SDK's
`taguru_langchain.ingest_connectors` module is the producer instead —
same normalized document shape, same source-file contract, and its own
checkpoint discipline (no separate manifest file — see
[ingest connectors](https://t0k0sh1.github.io/taguru/connectors.html#checkpoints)),
plus its own observability (run report, event log):

```python
from taguru_langchain.ingest_connectors import sync_references

report = sync_references(["manuals/", "https://example.com/guide"],
                          ingester=ingester, checkpoints=checkpoints)
```

Full contracts:
[`context` schema](https://t0k0sh1.github.io/taguru/schema.html) ·
[import](https://t0k0sh1.github.io/taguru/import.html) ·
[segment extraction](https://t0k0sh1.github.io/taguru/extract.html) ·
[ingest connectors](https://t0k0sh1.github.io/taguru/connectors.html) ·
[long-running ingestion](https://t0k0sh1.github.io/taguru/long-running.html)
(interrupt, checkpoint, resume).

A special case of bulk loading is your own repository:
[`taguru-code`](https://t0k0sh1.github.io/taguru/taguru-code.html) (a
third binary in the same crate) turns a git work tree into a code map
— `sync`/`watch` ingest it through the same source-file contract into
`$REPO/.taguru`, and `find`/`tree` answer "where is this symbol, what
does this file contain" in milliseconds with no server running, with
a built-in accuracy gate (`evalset`/`eval`, exit 3 on regression).
Fully offline by default — the one opt-in network path is a remote
`TAGURU_EMBED_URL`, which sends symbol signature lines to that
endpoint during `sync`.

## Configuration

Everything is environment variables. `taguru --help` lists every one;
`taguru --config taguru.env` reads the same `KEY=VALUE` file
`docker run --env-file` accepts, so one file drives both. The
load-bearing ones:

| Variable | Default | Role |
|---|---|---|
| `TAGURU_ADDR` | `127.0.0.1:8248` | Bind address ("TAGU" on a phone keypad) |
| `TAGURU_DATA_DIR` | `./data` | Data directory |
| `TAGURU_API_TOKEN` | — | Bearer token (everything but `/health`, `/live`, `/metrics`). Unset = unauthenticated, localhost only |
| `TAGURU_API_TOKENS` | — | Named keys (`"ci:tokA,laptop:tokB"`): the access log says which key, a leak costs one revocation. A key's name is its id (grants, rate limits and OAuth delegations key on it): 1–64 characters of `A-Z a-z 0-9 . _ -`, anything else refuses boot |
| `TAGURU_KEY_GRANTS` | — | Per-key grants as one JSON object: roles `read` ⊂ `write` ⊂ `admin`, optionally restricted to `contexts` listed by context **id** (the `id` column of `GET /contexts`; a display name refuses boot — a rename never moves a grant). A full grant object takes only `role` and `contexts`: any other key (`groups`, a typo like `context`) refuses boot and reload rather than silently granting every context, and a still-set `TAGURU_KEY_SCOPES` (the pre-0.10.0 name) refuses boot and refuses a reload (the previous table stays armed). These three are the auth table, and it hot-reloads — SIGHUP, or just editing the `--config` file — so rotation never costs a restart (see production notes) |
| `TAGURU_WAL` | on | fsync every acknowledged write before applying it — a crash loses nothing |
| `TAGURU_REPLICATE_URL` | — | Continuous replication to object storage (`s3://` / `gs://` / `az://` / `file://`), epoch-fenced; restore with `taguru restore`, or boot an empty directory straight from the bucket. Unset = off |
| `TAGURU_TAKEOVER` | off | `1` (or `serve --take-over`) acknowledges deposing the bucket's newest writer while it still looks alive, or contesting its claim from a never-hydrated directory with an older claim, or giving up the data of a hydrated directory whose claim the bucket no longer holds (recreated or rolled back) or that took changes without `TAGURU_REPLICATE_URL` — starting a writer against a bucket IS the promotion act |
| `TAGURU_REPLICA` | off | `1` (or `serve --replica`) serves the bucket lineage read-only, tailing it continuously: reads scale across replicas, writes answer 403 `read_only_replica` naming the writer, per-`context` lag on `/metrics` |
| `TAGURU_WRITER_URL` | — | Where a replica's write-refusal points clients (the writer's base URL / LB name); unset = the refusal names only the bucket's fence holder |
| `TAGURU_ROUTE_MAP` | — | `taguru router` only: the `context`→shard map file (`context-id = shard-url` for where a context lives, `name = shard-url` for where a new one lands, optional `* = shard-url` fallback); edits hot-reload via the file watch, or immediately on SIGHUP (unix) — no restart |
| `TAGURU_CACHE_BYTES` | 512 MiB | Resident budget for unpinned `contexts` (LRU eviction) |
| `TAGURU_RETRIEVAL_CACHE_BYTES` | 32 MiB | Exact-match result cache for recall/query/passage search — an identical request against an unchanged corpus answers without re-running the search; invalidated by the revision counters (`0` = off; below ~16 KiB seats no response at all, so it is pure cost rather than a smaller cache — a boot-time warning fires under that floor) |
| `TAGURU_SEMANTIC_CACHE_THRESHOLD` | unset (off) | Semantic tier over the exact cache, passage search only: a paraphrased query whose embedding cosine clears this floor (`[0,1]`; start at `0.94`) AND passes a negation/number/entity guard serves the equivalent earlier query's cached result. Needs the exact cache and `TAGURU_EMBED_PASSAGES` |
| `TAGURU_EMBED_URL` / `_MODEL` / `_API_KEY` | — | Semantic entry tier: an OpenAI-compatible `/embeddings` endpoint, or `local` to run the model in-process — `local` also requires `TAGURU_EMBED_MODEL` naming one of `taguru-code models` (e.g. `TAGURU_EMBED_URL=local TAGURU_EMBED_MODEL=paraphrase-multilingual-minilm-l12-v2-q`; not in the Docker image); unset keeps the entrance purely lexical |
| `TAGURU_EMBED_AUTO` | off | Re-embed changes with each flush — recommended whenever agents drive the ingest |
| `TAGURU_EMBED_PASSAGES` | off | Also embed paragraphs (the semantic lane of passage search); a corpus is much larger than its glosses, so the spend is opt-in |
| `TAGURU_SEMANTIC_FLOOR` | 0.35 | Floor for the semantic tier — a property of the embedding model; `taguru calibrate --context ID --probes FILE` measures it against a running server whenever you switch |
| `TAGURU_PUBLIC_URL` | — | Public base URL; enables OAuth on `/mcp` for claude.ai custom connectors |
| `TAGURU_RATE_LIMIT_PER_MIN` | 0 (off) | Per-key request budget — turn on whenever the server leaves localhost |
| `TAGURU_REQUEST_TIMEOUT_SECS` | 30 | Per-request budget; raise it when an embedding provider is configured |
| `TAGURU_EMBED_TIMEOUT_SECS` | 60 | Per-attempt ceiling for one embedding provider round trip; a request's remaining budget bounds an attempt further, and transient failures (transport, 429, 5xx) retry twice with backoff |
| `TAGURU_RERANK_URL` / `_MODEL` / `_API_KEY` | — | Optional reranker for `POST /contexts/{id}/evidence` (Cohere/Jina-compatible `/rerank`, #307); unset keeps evidence selection fully deterministic, at no network or credential cost |
| `TAGURU_RERANK_TIMEOUT_SECS` | 5 | Per-attempt ceiling for one reranker round trip; a request's remaining budget bounds an attempt further, and one transient failure retries with backoff — any failure degrades to the deterministic order rather than erroring |
| `TAGURU_MAX_CONCURRENT_HEAVY_OPS` | 2 | Shared ceiling for vocabulary audits and `context` compactions; excess calls get 503 + `Retry-After` (`0` disables) |
| `TAGURU_AUTO_COMPACT` | on | Ratio-triggered auto-compaction: each flush tick rebuilds at most the one worst `context` whose dead ratio exceeds `TAGURU_AUTO_COMPACT_RATIO` (0.5 — dead weight outgrew live content), behind the heavy-ops ceiling; `0` keeps compaction manual-only |
| `TAGURU_CONTEXT_QUOTAS` | — | Per-`context` ceilings as one JSON object (`{"<context id>": {"storage_bytes": …, "cache_bytes": …}}`, keyed by id like grants): `storage_bytes` refuses growth writes at the ceiling with 507 `storage_full` (retract/compact/delete stay open), `cache_bytes` bounds the `context`'s resident share — under cache pressure the over-share `context` is evicted first, so one hot `context` cannot evict the rest beyond its ceiling. A broken declaration refuses boot, like broken credentials |

The full table — durability ceilings, observability (`RUST_LOG`,
`TAGURU_LOG_FORMAT=json`, `OTEL_EXPORTER_OTLP_ENDPOINT`,
`TAGURU_LOG_SEARCHES`, per-`context` capacity gauges via
`TAGURU_METRICS_PER_CONTEXT`), body/concurrency caps — is in
[Getting started](https://t0k0sh1.github.io/taguru/getting-started.html)
and [Internal architecture](https://t0k0sh1.github.io/taguru/architecture.html).

## Running in production

- **The image is the server alone on `scratch`** — a ~13 MB static
  binary, no shell, no libc, nothing to patch. It runs as uid 65532,
  works with `--read-only` (/data is the only write target), stops
  gracefully (flush + usage sweep), and health-checks itself
  (`taguru health` — there is no curl on scratch).
  `docker build -t taguru .` builds the same image locally.
- **Verify what you pull.** Releases are signed (Sigstore keyless)
  and carry a real SBOM — the binary is built with `cargo auditable`,
  so every crate version rides in the executable itself — plus SLSA
  provenance naming the exact CI run; CI re-verifies all three from a
  clean runner on every release. The commands, and why the signing
  identity must be pinned exactly, are in
  [SECURITY.md](SECURITY.md#verifying-a-release); prefer a digest pin
  in deploys ([deploy/README.md](deploy/README.md)). A `latest` tag
  that never re-pulled itself, or an SDK a minor version off from the
  server, both show up as confusing errors rather than a version
  mismatch — see the [troubleshooting
  guide](https://t0k0sh1.github.io/taguru/troubleshooting.html) for
  the triage.
- **Linux is what's tested.** CI runs on `ubuntu-latest` and
  `ubuntu-24.04-arm` only, matching what's released — crates.io source
  and the Linux container image above, no Windows binaries. A few call
  sites are unix-specific (owner-only file creation, a durability
  fsync, SIGTERM-triggered graceful shutdown) and fall back to
  weaker-but-working behavior elsewhere (`#[cfg(not(unix))]`); macOS
  takes the unix code path but isn't covered by CI. Details:
  [CONTRIBUTING.md](CONTRIBUTING.md#platform-support).
- **One writer per data directory.** The directory admits one taguru
  process at a time (serve or import) via an advisory lock — dependable
  on local disks, *not* on NFS/EFS. Deploys are stop-then-start. Scale
  reads with replicas (below); scale writes by giving independent
  shards disjoint sets of `contexts` and putting `taguru router` in front
  (below) — `contexts` no longer need to cohabit to be searched or
  grouped together.
- **Key rotation never costs a restart.** The auth table —
  `TAGURU_API_TOKEN(S)`, `TAGURU_KEY_GRANTS` — hot-reloads on the
  running server: send SIGHUP, or (with `--config FILE`) just rewrite
  the file and the ~5s watch picks it up. Fail closed: a malformed
  edit keeps the previous table armed (loud log line +
  `taguru_keyring_reload_refusals_total` — alert on it, or a rotation
  you believe you performed silently never took), and a reload can
  never transition "tokens configured" → "no tokens"; disarming auth
  stays a restart-only decision. Each reload leaves one
  `taguru::audit` line naming the keys added / removed / rotated /
  regranted — names only, never token bytes. OAuth delegations minted
  from a removed key die with it, per-key rate-limit budgets carry
  over untouched, and in-flight requests judge against the old table
  or the new one, never a mix. On Kubernetes, mount the keys Secret
  as a volume and pass `--config`: `kubectl apply` a rotated Secret
  and the kubelet's atomic symlink swap reaches the watch by itself —
  no exec into the pod, no signal, no restart
  ([deploy/kubernetes.yaml](deploy/kubernetes.yaml) shows the
  wiring). Everything else — bind address, data dir, budgets — stays
  boot-time on purpose.
- **Read replicas; availability is promotion time.** `serve --replica`
  (or `TAGURU_REPLICA=1`) against the same `TAGURU_REPLICATE_URL`
  serves the bucket lineage read-only and keeps tailing it: every
  retrieval verb works from the replica's own copy (reads scale
  ~linearly with the pool), every write answers 403
  `read_only_replica` naming the writer (`TAGURU_WRITER_URL`), and
  each `context` is consistent at its applied watermark — staleness ≤
  shipping lag + poll interval, cross-`context` skew possible, all of it
  on `/metrics` (`taguru_replica_applied_seq` vs `_shipped_seq`,
  `_behind_seconds`). During a bucket outage a replica keeps serving,
  and starts on its own cache; a directory last used by a writer starts
  as a replica only once the bucket shows a newer writer. A replica
  doubles as the warm standby: losing
  the writer costs the **manual promotion** (drain the lag metric,
  start a writer against the bucket with `--take-over` if the old one
  crashed, flip the name — replicas re-aim at the new generation by
  themselves) plus the dead writer's un-shipped tail, which those
  metrics had on display. No leases, no auto-failover — by design; the
  runbook lives in the
  [architecture page](https://t0k0sh1.github.io/taguru/architecture.html#replicas)
  and is rehearsed by an integration test.
- **Sharding, with one front door.** `taguru router` is a stateless
  scatter-gather router over sharded instances: `TAGURU_ROUTE_MAP`
  names a file of two kinds of line plus an optional `* = shard-url`
  fallback (ADR 0058). A `name = shard-url` line decides where a NEW
  `context` lands, by the name a create carries. A
  `context-id = shard-url` line says which shard holds an existing
  `context`: the router sends there with no probe, and an import of
  that id lands there. The line is a hint, not the truth. If its shard
  answers 404, the router forgets it and probes next time, and an
  import or `group` write for an id that another shard holds is
  refused with 409 until the move or the line is fixed. For an
  unpinned id, the router asks the shards which one holds it (a `GET
  /contexts/{id}` probe with the caller's own credentials, which each
  shard's rate limit counts) and caches the answer, so only the first
  request naming an id (per router, and again after a map reload)
  pays a probe on every shard; `group` writes and imports always
  probe, because they decide where data lands. A write that involves a
  standing `group` also asks every shard for its grant verdict before
  the first one applies it, which each shard's rate limit counts too. `context` verbs proxy
  to the owning shard, and cross-`context` `recall`/`query`/`sources/search` and `groups` span
  every shard with the exact single-instance merge semantics — the
  equivalence is pinned by an integration test, cursors included
  (`after` anchors on the last match itself, so it forwards to every
  shard verbatim). `groups` exist on every shard under one id, each
  copy holding the members that live on its shard; `/import` splits
  its source stream by `context_id` (the shard holding the id, else
  its id line's shard, else the shard its `create` name routes to)
  and dry-run-preflights each
  shard's share of whole source files and projected `group` records alike,
  so a stream one instance would refuse with nothing applied is
  refused the same way here (a v0.9.7 stream is refused outright:
  import it into a single instance or into each shard directly — see
  [upgrading from 0.9.7](https://t0k0sh1.github.io/taguru/import.html#upgrading-from-0-9-7));
  `/mcp` works unchanged. No data directory, no state — run any number of routers
  behind one LB. Auth passes through: shards enforce keys and grants
  (keep their keyrings identical), the router holds none. A shard that
  answers an error fails the request whole; a shard that cannot be
  *reached* degrades fan-out reads to labeled partials (`unreached`
  in the envelope) and refuses routed verbs with 502
  `shard_unreachable`. Moving a `context`, in order: quiesce its
  writes → `taguru export` → DELETE it through the router (the old
  shard also sweeps its `group` projections) → point the context's
  id line at the new shard, and let every router reload the map →
  re-import through the router, which now places it on the new shard.
  Delete before re-import — a leftover copy keeps answering the old
  shard's slice of every `group` fan-out. The router refuses an id it
  finds on two shards, but it only looks when it probes: on its first
  request naming the id, after a map reload, and after its cached owner
  answers 404 or 409 or cannot be reached. Until then the cached owner
  keeps answering, so delete the stray on its shard directly.
- **Health and metrics.** `GET /health` is readiness (503 while the
  write path is degraded — route away, don't restart) and its `200`
  body names the server's own version (`{"status": "ok", "version":
  "…"}`). `taguru router`'s own `/health` always answers `200` with
  `router`/`shards`/`version` beside `status` — it reports the
  router's own state, not shard readiness, since the router has no
  degraded write path of its own to report; a load balancer wanting
  shard readiness must probe each shard's `/health` directly, not the
  router's. `GET /live` is liveness, `GET /metrics` is Prometheus
  text — [`deploy/observability/`](deploy/observability/) is a
  worked, actually-run Prometheus + Grafana setup scraping it,
  `docker compose up -d` away from a dashboard.
  `TAGURU_METRICS_PER_CONTEXT=all` (or top-`N` by disk size) adds
  per-`context` capacity gauges — disk bytes by file family, resident
  bytes, pinned, counts — measured at flush time, never by the scrape.
  Every request lands in the access log with its key, `context`, and
  latency; destructive operations additionally leave one
  self-contained `taguru::audit` line. Distributed tracing is opt-in
  via `OTEL_EXPORTER_OTLP_ENDPOINT`: the composed retrieval loop exports
  as a full span tree (resolve/describe/query/activate/citations/passage
  fallback, further nested into BM25/ANN/fuse lanes), not one flat
  request span — see
  [Tracing](https://t0k0sh1.github.io/taguru/tracing.html).
- **Backups.** Set `TAGURU_REPLICATE_URL` and the server continuously
  ships every file family — both log lanes tailed record-by-record,
  published files whole — to object storage (S3/GCS/Azure, credentials
  via each cloud's default chain): RPO becomes seconds of shipping lag
  (per-lane at `/metrics`) instead of a snapshot interval, DR degrades
  to bucket cross-region replication, and the bucket is epoch-fenced so
  a second accidental writer fail-stops loudly instead of corrupting
  the lineage. Recover with `taguru restore --out DIR` — or start a
  server on an **empty** directory with the same URL and it boots from
  the bucket directly: shared files and pinned `contexts` hydrate before
  the port opens, everything else on first touch, and local files that
  already match are reused without a download. That makes the volume a
  cache and recovery "start anywhere"; while the previous writer still
  looks alive, the boot demands `--take-over` / `TAGURU_TAKEOVER=1`
  first. A directory that claimed the bucket before and never hydrated
  from it needs the same once another writer has claimed, even if that
  writer stopped cleanly. So does a hydrated one whose own claim the
  bucket no longer holds, because it was recreated or rolled back: the
  bucket's data would replace it, so save it with `taguru export`
  first. The same goes for a directory that used the bucket before and
  then took changes without `TAGURU_REPLICATE_URL`, once the bucket holds
  another writer's data. Point-in-time alternatives, unchanged: `POST /flush` then
  snapshot the data directory (every writer is fsync+rename, so
  filesystem snapshots are safe at any instant; back up each `context`'s
  file family as a set) — or take the portable JSONL stream with
  `taguru export` (or `taguru export --url` against a live server,
  which — without `CONTEXT` arguments — enumerates and streams every
  `context` and `group` in one run; not a cross-`context` point-in-time
  snapshot, but internally consistent per `context`) and restore
  anywhere through `taguru import` /
  `POST /import`. Verify any of them with `taguru inspect` — images,
  passage snapshots, and WAL records carry CRC-32C checksums, so "ok"
  means the bytes were proven intact, not just parseable.
  Revision-heavy `contexts` reclaim themselves: once a `context`'s dead
  ratio passes `TAGURU_AUTO_COMPACT_RATIO`, the flusher rebuilds it on
  an upcoming tick — worst ratio first, one `context` per tick, as the
  heavy-ops ceiling allows (audit line +
  `taguru_auto_compactions_total` on `/metrics`). `taguru compact` and `POST /contexts/{id}/compact`
  remain for opted-out deployments (`TAGURU_AUTO_COMPACT=0`) and
  scheduled quiet-window sweeps; size targets with `taguru estimate`.
- **Recovering from a bad alias.** Alias registration takes effect
  immediately and resolves that spelling on every subsequent write — a
  wrong alias silently pulls all matching ingestion onto the wrong
  canonical from that moment on. `DELETE /contexts/{id}/aliases`
  only stops new contamination; it does not revisit associations
  already interned under the bad spelling, and there is no alias-node
  concept to enumerate them after the fact. To recover: delete the
  alias first so nothing more lands on it, then bound its live window
  by cross-referencing the WAL's `AliasConcept`/`AliasLabel` …
  `UnaliasConcept`/`UnaliasLabel` op order, the `aliases registered`/
  `aliases removed` `taguru::audit` lines (who, when, which
  namespace), and the general access log (every request against the
  `context`, by key and timestamp) — together they say precisely when
  the alias existed. Cross-reference that window against your own
  ingestion record (or the `source retracted`/`import source applied`
  audit lines, if the affected sources were re-imported rather than
  freshly asserted) to find which sources landed under the bad
  spelling, then retract each (`POST /contexts/{id}/sources/
  retract`) and re-import it under the correct one. There is no merge
  for two canonicals that already diverged before the alias was
  caught — unify them the way `compact` itself rebuilds a `context`:
  export both sides and re-import everything under the one you keep.
- **Passage search stays fast at 10,000 rows and up, without any
  configuration.** The semantic lane switches from an exact cosine
  sweep to a small hand-rolled IVF index the moment one `context`'s
  paragraph vectors reach that count — a compiled-in threshold, not a
  knob. The response shape, the floor, and every explain verdict never
  change; what can differ is the result set itself, since a true
  top-match can land in the wrong cluster and get missed. Measured at
  the threshold: ~6–14ms of exact-sweep CPU per query against under a
  millisecond indexed; benchmarked recall@10 is ~100%, though the only
  enforced regression guard is recall@50 at 80% — a `cargo test`
  assertion against synthetic vectors, not a measurement of your own
  corpus's search or citation quality. Measuring that, and gating CI
  on it, is
  [`taguru evaluate`](https://t0k0sh1.github.io/taguru/evaluate.html)'s
  job.
- **A flaky embedding provider degrades instead of stalling every
  request.** Three consecutive failed provider calls open a circuit
  breaker (an answer that refuses one request's content, HTTP 400, 413
  or 422, is not a failed call, and neither is a call the request's own
  budget cut short while the provider was answering others); while it's
  open, every embedding attempt fails fast instead
  of paying the provider's full timeout, and the lanes behind it
  degrade exactly as they do when no provider is configured
  (`sources/search` serves its lexical lane, `resolve` serves lexical
  candidates or answers the existing `embeddings_failed`). After a 30s
  cooldown a single probe decides whether to close it again. State,
  opens, and short-circuit counts are on `/metrics` as
  `taguru_embedding_breaker_state`, `_consecutive_failures`,
  `_opened_total`, and `_short_circuits_total` (present only once a
  provider is configured). Independently, each provider call's own
  deadline is the smaller of `TAGURU_EMBED_TIMEOUT_SECS` and the
  request's remaining budget, and SIGTERM/SIGINT abandons an in-flight
  provider wait outright — a graceful stop no longer waits out the full
  timeout ladder (up to 180s at the defaults, measured down to under a
  second).

Worked deployments, probe wiring, and the reasoning behind them:
[Docker Compose](https://t0k0sh1.github.io/taguru/docker-compose.html) ·
[Kubernetes](https://t0k0sh1.github.io/taguru/kubernetes.html) ·
[AWS](https://t0k0sh1.github.io/taguru/aws.html) ·
[Azure](https://t0k0sh1.github.io/taguru/azure.html) ·
[Google Cloud](https://t0k0sh1.github.io/taguru/gcp.html) —
the manifests themselves are in [deploy/](deploy/).

## SDKs and examples

Official clients live in [sdk/](sdk/): `taguru` for Python and for
TypeScript (one identical surface — typed models, retries, pagination,
batched writes, the `retrieve()` loop, and the opt-in budgeted
`assemble_evidence()` package), and `langchain-taguru` for Python and
JS/TS (a retriever that merges both lanes, and an ingester that
decomposes LangChain Documents into the graph).

```sh
pip install taguru        # or: pip install langchain-taguru
npm install taguru        # or: npm install langchain-taguru
```

Library-level examples live in [examples/](examples/) — one directory
per example, each with its own README. Runnable LangChain use cases
(RAG QA with citations, governed ingestion, conversational long-term
memory, [budgeted evidence assembly](examples/langchain/evidence_assembly/))
live in [examples/langchain/](examples/langchain/); each is a
Python and a TypeScript program mirrored line for line, and
[local_rag](examples/langchain/local_rag/) builds a fixed, fully local
RAG corpus from PDFs with Ollama — the reference code for the [local RAG
walkthrough](https://t0k0sh1.github.io/taguru/local-rag-walkthrough.html).

## License

MIT — see [LICENSE](LICENSE).
