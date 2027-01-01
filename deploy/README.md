# Deploying taguru

Worked examples of the model the main README documents under
"Deployment and availability": one node, one writer, one data
directory.

- [`docker-compose.yml`](docker-compose.yml) — a single host: named
  volume, loopback port, graceful stop.
- [`kubernetes.yaml`](kubernetes.yaml) — `replicas: 1` +
  `strategy: Recreate` on a ReadWriteOnce volume, with the probe
  wiring (`startupProbe`/`livenessProbe` on `/live`, `readinessProbe`
  on `/health`) and the scratch image's uid handled.
- [`kubernetes-stateless.yaml`](kubernetes-stateless.yaml) — the same
  single writer with the bucket as the source of truth: emptyDir
  instead of the PVC, the pod hydrates from `TAGURU_REPLICATE_URL` at
  boot (pinned contexts first, the rest lazily). Its header states
  what the variant trades away (a crashed pod's un-shipped tail) and
  why it bakes `TAGURU_TAKEOVER=1` in.
- [`kubernetes-replicas.yaml`](kubernetes-replicas.yaml) — a read
  pool beside either writer manifest: `replicas: N` of
  `TAGURU_REPLICA=1` pods tailing the same bucket behind their own
  `taguru-read` Service. Reads scale with the pool; writes answer
  403 naming the writer (`TAGURU_WRITER_URL`); per-context lag —
  the promotion-time RPO — is on `/metrics`. Its header carries the
  manual-promotion runbook in short form.

- [`observability/`](observability/) — Prometheus scraping `/metrics`
  plus a provisioned Grafana dashboard on top, `docker compose up -d`
  away from either variant above. The
  [README there](observability/README.md) is a worked, actually-run
  procedure, not just a compose file: request rate/latency by route,
  in-flight requests, errors by kind, search outcomes, cache hit
  ratio, and per-context disk bytes, every panel keyed to a metric
  name that's really in `src/metrics.rs`.

When several writers each own a disjoint set of contexts, `taguru
router` puts one front door on the fleet: a stateless router (no
volume, no keys — shards enforce auth) whose `TAGURU_ROUTE_MAP` file
says which shard holds a context (by id) and where a new one lands
(by name), with groups and cross-context
search spanning every shard under the single-instance merge
semantics. The `docker-compose.yml` carries a commented example;
the topology notes live in the
[Kubernetes page](https://t0k0sh1.github.io/taguru/kubernetes.html#sharding).

[`kustomize/`](kustomize/) packages the same manifests for
`kubectl apply -k`: the raw files above as verbatim bases, overlays
for the stateless / replicas / router variants (the router overlay is
the two-shard fleet worked out — writer shards, the route-map
ConfigMap, the front-door Deployment), and the knob retunes (image
tag, storage, resources, probes) as documented patches. Its README
records why kustomize over a Helm chart; `verify.sh` — run by CI on
every PR touching `deploy/` — keeps the in-tree manifest copies
byte-identical to the raw files, schema-validates every rendered
configuration, and keeps the base render-equivalent to
`kubernetes.yaml`.
Moving a context, in order: quiesce its writes → `taguru export` →
DELETE it through the router (the old shard drops it, group
projections included) → point the context's id line at the new
shard + rolling router restart → re-import through the router, which
now places it there.

All pin the image version on purpose (`latest` moves), keep the
credentials out of the manifest, and leave TLS to the layer in front —
a bearer token is the whole credential, so nothing here publishes the
port beyond loopback or the cluster.

A tag pin is a convention; a digest pin is a guarantee — a tag can be
re-pushed, a digest names one immutable manifest. Take the digest from
`cosign verify` (see [Verifying a
release](../SECURITY.md#verifying-a-release), which also checks the
signature and reads the SBOM/provenance) and append it to the image
line of any manifest here:

    image: ghcr.io/t0k0sh1/taguru:0.14.0@sha256:f9ed7fafc8ac5790905b80b235c72f37385944a94f06338437eabc328ebd8dd2

The tag stays for humans; the digest is what the runtime resolves.
With kustomize, the `images:` stanza takes `digest:` alongside
`newTag:` — see [kustomize/README.md](kustomize/README.md).

Backups and restores are the same everywhere: set
`TAGURU_REPLICATE_URL` for continuous shipping to object storage
(recover with `taguru restore` — or just start a server on an empty
directory with the same URL and let it boot from the bucket; RPO ≈
seconds of shipping lag), or `POST /flush` and snapshot the volume for
a point-in-time copy (or `taguru export` for the portable stream);
verify either with `taguru inspect`. With a replica pool tailing the
bucket, availability is promotion time: drain the replica's lag
metrics to zero, start a writer against the bucket, flip the name —
the runbook is in the architecture docs, and what the bucket never
received (the dead writer's un-shipped tail) is the honestly-stated
RPO. Without replicas, availability is restore time — rehearse
whichever is the plan. Starting a writer against a bucket IS the
takeover act: while the previous writer looks alive (no clean stop, a
heartbeat within the last 300s; a stop that left its generation
incomplete in the bucket is not a clean one), the boot demands `--take-over` /
`TAGURU_TAKEOVER=1` before it deposes them. A data
directory that claimed the bucket before and never hydrated from it
also needs it once another writer has claimed, even if that writer
stopped cleanly. So does one that did hydrate and whose own claim the
bucket no longer holds, because it was recreated or rolled back;
save its data with `taguru export` first. The same goes for a
directory that used the bucket before and then took changes without
`TAGURU_REPLICATE_URL`, once the bucket holds another writer's data;
`serve --replica` refuses it. A replica never needs
`--take-over`, because it deposes nobody, but `serve --replica` refuses
a directory a writer used until the bucket shows that another writer
took over from it.

For a worked AWS mapping of this model — EC2/EKS compute, EBS-only
storage (never EFS), ALB + ACM in front, ECR pull-through cache, DLM
snapshot backups — see the
[AWS guide](https://t0k0sh1.github.io/taguru/aws.html); `kubernetes.yaml`
applies to EKS as-is once the EBS CSI driver and a gp3 StorageClass are
in place.

The Azure mapping — VM or AKS compute, Managed Disk-only storage (never
Azure Files), Application Gateway in front, direct Azure OpenAI
embeddings — is the
[Azure guide](https://t0k0sh1.github.io/taguru/azure.html);
`kubernetes.yaml` applies to AKS as-is, with no storage setup at all
(the default StorageClass is already the Azure Disk CSI driver).

The Google Cloud mapping — GCE or GKE compute, Persistent Disk storage
(never Filestore), an external HTTPS load balancer in front, Vertex AI
embeddings behind a LiteLLM bridge, and a Regional Persistent Disk for
cross-zone failover with no snapshot restore in the path — is the
[Google Cloud guide](https://t0k0sh1.github.io/taguru/gcp.html);
`kubernetes.yaml` applies to GKE Autopilot as-is, verified live: the
only changes Autopilot makes are additive (an `ephemeral-storage`
default, a `seccompProfile`), never an override.

## Upgrading from 0.9.7

0.10.0 does not boot a data directory 0.9.7 wrote, and so does not boot
from a replication bucket 0.9.7 shipped either: contexts and groups now
have ids, and the old directory is refused at startup, naming the
migration. Moving the image tag alone therefore stops the server. Migrate
first, keeping the old directory or bucket as your backup:

1. With 0.9.7 still installed, stop the server and export the whole
   directory offline: `taguru export --out DIR`. For bucket-backed data,
   first materialize the directory with 0.9.7's
   `taguru restore --out DATA URL`, then export that.
2. Volume-backed (`docker-compose.yml`, `kubernetes.yaml`): give 0.10.0
   a new, empty volume and run `taguru import DIR` against it before the
   first start.
3. Bucket-backed (`kubernetes-stateless.yaml`, and the writer the
   replicas of `kubernetes-replicas.yaml` tail): point
   `TAGURU_REPLICATE_URL` at a new, empty bucket or prefix, start the
   0.10.0 writer, and load the export with `POST /import` on that
   instance; start the replicas against the new bucket afterwards.
4. Behind `taguru router`, migrate each shard on its own, as above.
   `POST /import` through the router refuses 0.9.7 files.

The steps in full, and how the 0.9.7 records map onto ids, are in
[Upgrading from 0.9.7](https://t0k0sh1.github.io/taguru/import.html#upgrading-from-0-9-7).
