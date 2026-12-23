# Running the server on Kubernetes

[`kubernetes/reports.yaml`](kubernetes/reports.yaml) and [`kubernetes/hpa.yaml`](kubernetes/hpa.yaml) run the server as
many small pods. They need Kubernetes 1.33, metrics-server, and on every node the
[seccomp profile](seccomp/README.md) of Chromium's sandbox: see [What a node needs](#what-a-node-needs).

```bash
scripts/create-reports-api-key.sh
kubectl -n <namespace> create secret generic reports-auth --from-env-file=.reports-secrets/server.env
kubectl -n <namespace> apply -k deploy/kubernetes          # after setting the image
kubectl -n <namespace> apply -f deploy/monitoring/prometheus.yaml   # with the Prometheus operator
```

**While the .NET server (up to 0.26.2) runs in the same namespace**, apply [`beside-dotnet`](beside-dotnet/kustomization.yaml)
instead of `kubernetes`. The names in `kubernetes` are those its manifests had, so it would replace that server.
`beside-dotnet` adds a second one, `reports-rust`, with a Service, an autoscaler, and a name in metrics of its own.

Pods that call the server need the label `reports-client: "true"`.

**Clients must retry `429` and `503`** after `Retry-After`. That is how a full pod says "try another one": the limits
are per pod, and a Service spreads connections, not work.

## What a node needs

Chromium runs with its own sandbox, which needs unprivileged user namespaces. The pod therefore
uses the seccomp profile deploy/seccomp/chromium.json (Docker's default plus those namespaces; see
deploy/seccomp/README.md) instead of RuntimeDefault, which denies them. Install the file on every
node that can run the pod, under the kubelet's seccomp root:
  /var/lib/kubelet/seccomp/atli-reports/chromium.json
for example with your node provisioning, or by copying it onto each node. Without it the kubelet
cannot create the container ("cannot load seccomp profile"); under RuntimeDefault the browser
cannot start and /health/details says why. The file is already resolved for containers without
capabilities, because containerd reads Localhost profiles as plain OCI seccomp and ignores
Docker's conditional rules. The profile lets every process in the pod, not only Chromium, create
user and network namespaces with capabilities inside them, which widens the kernel surface open
to a compromised server; deploy/seccomp/README.md ("What the profile allows") explains the trade.

The pod also runs in a user namespace of its own (hostUsers: false): its user IDs map to an
unprivileged range on the node, not to the node's own. The capabilities the profile lets a process
hold in the namespaces it creates then belong to that range, which narrows what a compromised
server or browser process could do with them; kernel code they reach stays exposed. Chromium nests
its sandbox's namespaces inside the pod's. This needs Kubernetes 1.33 or later (on by default;
GA in 1.36), containerd 2.0+ or CRI-O 1.25+, and Linux 6.3+ on the node for the idmapped mounts
volumes need. A node that cannot run it fails to start the pod (validated only in kind); remove
the line on such clusters. Where the UserNamespacesSupport feature is off (before 1.33, unless
enabled), the API server drops the field and the pod runs with the node's users, so check that
`kubectl get pod -o jsonpath='{.spec.hostUsers}'` prints false.

Ubuntu 23.10+ and 24.04 nodes also restrict unprivileged user namespaces through AppArmor
(kernel.apparmor_restrict_unprivileged_userns=1), for AppArmor-unconfined processes. Containers
under Docker's default AppArmor profile keep the sandbox there (verified in CI on Ubuntu 24.04
with Docker 28.0.4); pods under containerd's default profile on Ubuntu nodes were not tested. If
the browser fails closed on such a node, check its AppArmor profile first. Pods that run
AppArmor-unconfined need the sysctl set to 0 on the node; kind clusters are one case, because
containerd inside a kind node applies no AppArmor profile. Only for trusted HTML on nodes that
cannot allow user namespaces, use RuntimeDefault and set ReportsEngine__Browser__NoSandbox=true
instead.

## Pod sizes

| CPU request, limit | Memory | `/tmp` | Conversions at once | Queue | Per caller | For |
| --- | --- | --- | --- | --- | --- | --- |
| 500m, 1 | 512Mi | 128Mi | 1 | 4 | 8 | Documents of a few pages. The 49-page table does not fit: it needs 1Gi |
| **1, 2** | **1Gi** | **128Mi** | **1** | **8** | **16** | **The default: everything in `benchmarks/fixtures`** |
| 2, 3 | 2Gi | 256Mi | 2 | 8 | 16 | Many long documents, or fewer pods |

**If documents may be hostile**, set `ReportsEngine__Browser__MaxProcessMemory` to `629145600` (600 MiB) in the 1Gi pod.
Then nothing we tried got it killed. The price is long documents: the 49-page table needs more than 700 MiB and fails.

Take WebGL away as well, unless their charts need it: `ReportsEngine__Browser__ExtraArguments__0` set to
`--disable-3d-apis`. Without a graphics card, Chrome draws WebGL with code that it generates in its GPU process, and
[advises against that](https://chromium.googlesource.com/chromium/src/+/main/docs/gpu/swiftshader.md) for content that nobody
trusts.

A pod for invoices alone works with 256Mi. With 128 MB nothing was killed, but in 3 of 7 runs it did a small part of
the work, because the kernel kept dropping Chrome's program from memory and reading it again.

## Why these values

| Setting | Value | Reason |
| --- | --- | --- |
| Conversions at once | 1 per CPU requested | Two on one CPU are no faster and need twice the memory |
| CPU limit | Above the request | One conversion uses up to 1.3 CPUs for moments: an invoice takes 34 ms with a limit of 2, 57 with 1. The request is what a busy node guarantees |
| Memory | Request = limit | Memory cannot be taken back from a pod. A document may use the limit less 200 MiB, shared by the conversions at once, and Chrome's main process half of the limit and 128 MiB. A document that needs more fails alone, or, if it was the main process, with those that run beside it |
| `/tmp` | In memory, 128Mi | PDFs wait there. It counts towards the memory limit, so it is small: a larger PDF is an error for its caller |
| Queue | 8, for at most 10 s | Covers a burst while new pods start. Whoever waits longer is better off with another pod |
| `ReportsEngine__MaxSignalWait` | 8 s | A document that waits for a signal holds the only slot. Shorter than the queue's 10 s, so that whoever waits behind it still gets a turn |
| `ReportsEngine__ConversionTimeout` | 30 s | The longest a conversion takes before its client gets a `504`, waiting for the slot included. When Chrome hangs, the slot is free only once the page is given up. Below the 90 s of a whole request and the 100 s after which many HTTP clients give up, so that they hear why. The slowest fixture takes 2 s on one CPU; raise it for documents that need more |
| `ReportsEngine__Browser__Transport` | `Pipe` | The default, said explicitly: Chrome opens no port, and exits with the server |
| Per caller | More than running + queued | One application may use a whole pod, and hears the queue's `503` when it is full. `Atli.Reports.Client` retries that, but not the `429` of this limit. With several applications, give each less, so that none can fill the queue, and have them retry `429` |
| `minReadySeconds` | 15 s | A rollout replaces an old pod only when the new one has stayed ready for longer than the 10 s in which a browser that dies counts as broken |
| `startupProbe` | Every second | Ready 1.2 s after the container starts, instead of 4.7 with a probe every 5 s |
| `HostOptions__DrainDelay` | 5 s | A pod still gets new connections after it was told to stop, until every node knows |
| Grace period | 100 s | The 5 s, 80 s for `HostOptions__ShutdownTimeout`, and at most 12 after it: 5 for Chrome to close, 5 for the last telemetry to a collector that does not answer, and 2 for the log and the exit. Change them together |
| `replicas` | Not set | It would undo the autoscaler's number on every apply |
| Autoscaling | 60% of the CPU request | A conversion is almost all CPU. A busy pod is at 100 to 130%, so there is time to start others |
| Disruption budget | `maxUnavailable: 1` | `minAvailable: 1` would let a node upgrade remove all pods but one |
| Topology spread | A preference | On a full cluster, two pods on one node are better than one pod |
| `enableServiceLinks` | `false` | Keeps the namespace's Services out of the environment |

## When something is wrong

[`monitoring/prometheus.yaml`](monitoring/prometheus.yaml) has the scrape rule and these alerts. Prometheus has to run in the
namespace `monitoring`, or the network policy keeps it out.

| Alert | Look at | Usual reasons |
| --- | --- | --- |
| `ReportsPodsUnavailable` | `kubectl describe pod`, then the log | No seccomp profile on the node: the container is not created. No sandbox or a missing library: the log has Chrome's own words |
| `ReportsOutOfMemory` | Which caller sent what: the audit lines before the restart | A document with several very large canvases, or a pod that is too small for its documents |
| `ReportsConversionsFail` | The `outcome` of `atli_reports_conversion_duration_seconds_count` | `Timeout`: documents too slow for `ConversionTimeout`, or a busy node. `RenderFailed`: often one caller's new template |
| `ReportsRefusesWork` | `reason` of the two `rejections` metrics | `queue_full`, `queue_timeout`: too few pods. `caller_limit`: one caller sends more at once than it may |
| `ReportsAtMaximum` | `kubectl describe hpa` | Raise `maxReplicas`, if the cluster has room |
| `ReportsBrowserFails` | `/health/details` (needs the permission `reports.diagnostics`) | `launch`, `sandbox`, or `page`: it starts but opens no page |

Every conversion leaves one line in the log with its caller, status, time, and trace. The trace is the `traceId` in the
problem that the client got, so either leads to the other. A `401` says in the log, and only there, why: which key expired,
or that the clocks differ. A setting without effect is a warning at the start.

### Tenants that distrust each other

**Give each its own Deployment**, with its own API key, in a namespace of its own. One pod is one trust domain: its
documents share Chrome's main process, `/tmp`, the memory limit, and the only slot. Chromium's sandbox and a browser
context for each conversion keep a document from another's content, but that is a second line of defence and not a border
between customers: a flaw in Chrome crosses it, and a document that exhausts the pod's memory takes its neighbours along.

- If callers should not see that there are several deployments, put the server's
  [gateway mode](../docs/engine/server.md#gateway-mode) in front. It authenticates, finds the tenant's own renderer,
  and forwards the document to it.
- Whoever takes HTML from *its* users has as many tenants as users that distrust each other.
- Limits by caller (`MaxConcurrentRequestsPerCaller`, taking turns in the queue) are for applications of one owner that
  should not crowd each other out. They are fairness, not isolation.

[docs/security.md](../docs/security.md) has the whole picture.

### Scaling on conversions instead

Documents that wait for a signal hold a pod's slot and use no CPU. `hpa.yaml` has the alternative; this is its rule for
[prometheus-adapter](https://github.com/kubernetes-sigs/prometheus-adapter):

```yaml
- seriesQuery: 'atli_reports_conversion_active{namespace!="",pod!=""}'
  resources: { overrides: { namespace: { resource: namespace }, pod: { resource: pod } } }
  name: { as: reports_conversions }
  # A pod reports the queue's length only once something has waited.
  metricsQuery: >-
    sum by (namespace, pod) (atli_reports_conversion_active{<<.LabelMatchers>>})
    + (sum by (namespace, pod) (atli_reports_queue_length{<<.LabelMatchers>>})
    or 0 * sum by (namespace, pod) (atli_reports_conversion_active{<<.LabelMatchers>>}))
```

## What was measured

On 2026-12-23, on an ARM64 Mac that other work kept busy, in Docker and in a kind cluster (Kubernetes 1.36.4, two
workers).

| | Result |
| --- | --- |
| 10 pairs of rolling restarts, and a node drain, under load | 0 of about 7,900 requests met a refused, reset, or cut connection. Up to 136 got a `429` and 7 a `503`, because ten clients met on one pod |
| The same without a drain delay | 11 requests lost in 2 pairs |
| Scale-out from 1 to 3 pods | The autoscaler reacted after 25 s, then a pod was ready in 2 s. 3,389 requests, none lost; clients with open connections reached the new pods |
| Documents that wait for a signal | CPU stayed under 6%; the conversions metric scaled from 1 to 3 |
| Documents that are too big (60,000 rows, a PDF of 144 MB) | An error for their caller; others were served meanwhile |
| Documents made to exhaust memory, in all three sizes: 200 blobs of 5 MB, 200 states of 4 MB in `history.pushState`, 60,000 rows, six images of 4000 x 4000 pixels | Each failed or converted alone, and invoices beside them were served. Blobs end Chrome's main process, so a conversion beside them got a `503`. Before Chrome's main process had a limit, such documents killed the pod |
| **Three to six canvases of 4000 x 4000 random pixels, in 1Gi** | **The kernel killed one of Chrome's processes. Kubernetes then restarts the container, 1 s for everybody in it.** Canvases are shared memory, which no limit of a process counts. 1408Mi did not help. 512Mi and 2Gi held |
| Network policy | Pods without the label and the internet were out of reach, the metrics port as well |

Not measured: AMD64 nodes, a managed cluster, more than one zone, nodes with AppArmor, a cluster too small for the
pods, and days of running.

## Publishing

A GitHub release publishes this server as `ghcr.io/atlitech/reports-server`, for AMD64 and ARM64, with an SBOM, provenance,
and an attestation. **Up to 0.26.2 that image is the .NET server; from 0.27.0 on it is this one.** To go back, set the tag to
`0.26.2`.

1. Set the version in `Directory.Build.props` and in `rust/Cargo.toml`, and run `cargo check` in `rust` for the lock file.
   `release.yml` refuses a tag that is not both.
2. Publish a GitHub release with that tag. One with a suffix, such as `0.27.0-preview.1`, moves neither `latest` nor
   `0.27`, so nobody gets it without asking for it. The NuGet packages of the same version are published with it.
3. When `main` pins a newer Chrome or base image, `server-image-refresh.yml` rebuilds the newest release with it. It
   leaves releases of the .NET server as they are, so **0.26.2 gets no newer Chrome any more**.

The SBOM will probably miss the Rust crates, because the binary is stripped: `cargo auditable` would keep their list in it.
`rust.yml` checks them for known vulnerabilities every night.
