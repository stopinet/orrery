# Orrery

A native, multi-cluster Kubernetes desktop client written in Rust: GPUI through
[gpui-kit](https://github.com/longbridge/gpui-kit) for a GPU-rendered UI,
[kube-rs](https://kube.rs) for the cluster layer. This is **v0.1, the MVP**:
read-only apart from a few confirmed actions (reconcile, suspend and resume Flux
objects and CronJobs, restart, scale, pause and roll back a workload, run a CronJob
now, cordon a node, delete a pod), editing an object's YAML with a
reviewed diff, a shell in a container and port forwarding, every kubeconfig context as an independent live session, and one combined
view across clusters.

![Cluster hub](docs/screenshots/hub.png)

| | |
| --- | --- |
| ![Pods across clusters](docs/screenshots/pods.png) | ![Health](docs/screenshots/health.png) |
| ![Logs merged across replicas](docs/screenshots/logs-all-replicas.png) | ![Command palette](docs/screenshots/palette.png) |
| ![Pod summary](docs/screenshots/pod-summary.png) | ![Read-only YAML](docs/screenshots/yaml.png) |
| ![Custom resources with CRD printer columns](docs/screenshots/custom-resources.png) | ![Flux Kustomization detail](docs/screenshots/flux-detail.png) |

| | |
| --- | --- |
| ![Flux resource graph](docs/screenshots/flux-graph.png) | ![Why a Flux object is not ready](docs/screenshots/flux-causes.png) |
| ![Flux overview across clusters](docs/screenshots/flux-overview.png) | ![A nested Kustomization opened in the graph](docs/screenshots/flux-graph-nested.png) |

## What's in v0.1

- **Cluster hub**: one card per kubeconfig context with its colour, distribution,
  server version, state (Connecting, Live, Degraded, Auth expired, Offline), node,
  pod and warning counts, provider and a *Production · read-only* badge for
  production contexts (see *Actions* for which ones, and for allowing changes there).
  Open, Retry or Sign in again.
- **Sidebar** as in the design: back/forward, multi-select cluster switcher, search
  (Ctrl/⌘K), collapsible groups with a guide line, GitOps group only when Flux CRDs
  exist (red dot when a Flux object fails).
- **Live tables** for Pods, Deployments, ReplicaSets, DaemonSets, StatefulSets, Jobs,
  CronJobs, Nodes, Namespaces, Events, Services, Ingresses, ConfigMaps, Secrets and
  Flux objects, across all selected clusters with a Cluster column. Namespace picker,
  text filter (`payment`, `status!=Running`, `ns=payments`, `app=web`), status tabs
  (All / Problems / Pending / Completed) and sorting on every column.
- **More resource tables** in the design's sidebar groups: Leases; Endpoints
  (EndpointSlices) and Network policies; Autoscalers and Disruption budgets; Volume
  claims, Volumes and Storage classes; Service accounts, Roles (with ClusterRoles) and
  Role bindings (with ClusterRoleBindings); CRDs, Webhooks (validating and mutating)
  and Priority classes. Detail pages list RBAC rules, binding subjects, endpoints,
  webhook targets and storage class parameters.
- **Helm releases** from Helm's release Secrets: status, revision and update time
  from their labels (watched metadata-only), newest revision per release with the
  revision history on the detail page. Chart and app version come from the release
  payload of each current revision, fetched once and decompressed; Orrery keeps only
  the chart metadata and discards the rest (manifests, values). Without `get` on
  Secrets the Chart column stays empty.
- **Custom resources**: every non-built-in API group a cluster serves appears under
  *Custom Resources*; a group opens a table per kind with the CRD's printer columns
  (`additionalPrinterColumns`, JSONPath subset) and a status from the `Ready` condition.
- **Flux detail views**: source (linked), path or chart, interval, applied and last
  attempted revision, dependencies and every condition. A Kustomization lists the
  objects it applied with their live status (unhealthy and missing ones first, each
  linked to its detail page; kinds the cluster does not serve show as *Not watched*,
  kinds Orrery may not list as *Couldn't load* with the error); objects applied by
  Flux link back to their Kustomization or HelmRelease (*Managed by*).
- **Flux overview** (GitOps › Flux overview): every Kustomization and HelmRelease in
  the selected clusters, grouped by cluster and most urgent first (failing, ready
  with problems below, reconciling, suspended, healthy). Each row shows its own
  status, the applied revision (chart version for a HelmRelease) and what is wrong
  below it with the way down to the culprit as links, its *Reconcile* and *Suspend*
  (or *Resume*) buttons (see *Actions*) and a link to its graph. A filter shows only
  what needs attention; clusters without Flux are named.
- **Flux graph**: a *Graph* tab on Kustomizations and HelmReleases draws the source,
  the object, what it applied (inventory, or helm-controller's labels for a
  HelmRelease), what those own (ReplicaSets, Jobs, Pods) and the pods each Service
  selects (blue edges; a Service selecting none is flagged) as a left-to-right tree.
  Nested Kustomizations and HelmReleases open in place (+N), with their problems
  counted while closed. Live status on every node, red edges along the path to
  anything unhealthy, long runs of one kind collapsed into a "N more" node; drag to
  pan, Ctrl/⌘ + scroll or pinch to zoom, click a node to open it. Opening a nested
  object or a "N more" node brings what it added into view, zooming out only as far
  as needed. While kinds the graph needs are still loading, the problem count reads
  "N+" with *Loading…*. Tab, zoom, pan and opened nodes are remembered when you go
  back. Being a tree, it draws an object once under each parent (a pod under its
  ReplicaSet and under every Service that selects it); hovering one copy lights up
  all of them and the lines to them, dims the rest, and the hint line says where
  they are ("drawn 2×: under ReplicaSet … and Service …"). This works in every graph.
- **Workload graphs**: Deployments, StatefulSets, DaemonSets, Jobs and CronJobs get
  the same *Graph* tab: their ReplicaSets and pods, the ConfigMaps, Secrets and
  claims their pods use (a missing one is flagged; optional ones, and any while no
  pods run, only warned about), a StatefulSet's template claims, and the Services
  selecting their pods with the Ingresses routing to those. An Ingress graphs the
  Services it routes to and their pods (a missing backend is flagged), a Service its
  pods and the Ingresses in front of it. A pod graphs its owners to its left (up to
  the Deployment or CronJob), the ConfigMaps, Secrets and claims it uses, and the
  Services selecting it with their Ingresses; its "why it's not ready" card lists
  only what it depends on. A node graphs the pods running on it (finished ones no
  longer use it), each under the workload it belongs to (a Deployment rather than
  its ReplicaSet; static pods and pods without owners sit right below the node).
  A workload there is coloured and ordered by its pods on this node ("3 pods here",
  "1 of 3 unhealthy"), not by its own status, which covers other nodes too; only
  those pods count as problems, so the "needs attention" card answers what on this
  node is broken.
  Blue edges are selectors, routes and references rather than ownership.
- **Kind icons**: graph nodes and the detail page's header show the Kubernetes
  community icon for the object's kind (Pods, workloads, Services, Ingresses,
  EndpointSlices, NetworkPolicies, ConfigMaps, Secrets, volumes and storage classes,
  Namespaces, Nodes, HPAs, RBAC and CRDs), tinted to the colours of Orrery's kind
  pills. Kinds the set has no icon for (Flux, Helm releases, Events, Leases,
  webhooks, PodDisruptionBudgets, PriorityClasses, custom resources) show none, and
  a custom resource named like a built-in kind does not borrow its icon.
- **Why it's not ready**: any object with a graph that has something broken below it
  lists the causes on its Summary: failed Flux objects and otherwise the deepest
  unhealthy object on each red path (the crashing pod, not the Deployment above it),
  each with the way down to it, what is wrong (a crash loop's last exit code, an image
  pull error, a missing applied or referenced object) and its latest Warning event.
- **CPU and memory bars** from metrics.k8s.io (polled every 15 s while pods or nodes
  are visible): usage with a request tick and a limit tick; blue, yellow above the
  request or at 80 % of the limit, red at 90 % of the limit; exact numbers on hover;
  `–` without metrics.
- **Usage history**: pod, node and workload pages show CPU and memory over the last
  15 minutes as sparklines, with the current value, the peak, and the request and
  limit (a node's allocatable) as lines, so a brief spike reads differently from
  steady pressure. A workload's history sums its running pods, including those a
  rollout has replaced (even once their ReplicaSet is gone), against the summed
  requests and limits of its running pods (shown only when every pod sets them).
  Readings come from the polls above and are kept in memory only, for the app's
  lifetime: pod readings are recorded while pods are watched, node readings while
  pods or nodes are, and anything older than 15 minutes is not shown.
- **Object detail**: breadcrumb, status, Summary (containers with state and exit
  codes, node, IP, owner, QoS, image, age, recent events), Events and a
  tree-sitter highlighted YAML view (`managedFields` hidden by default, Secret
  values never shown).
- **Edit YAML**: *Edit* on the YAML tab fetches the object afresh and opens it
  without what the server owns (`status`, `managedFields`, uid, resource version,
  timestamps; they are sent back unchanged). *Review changes* reads the YAML
  (YAML 1.2: `yes` and `on` are words), refuses a changed name, namespace, kind
  or apiVersion, asks the cluster to try the change without storing it (a dry
  run: its validation and admission webhooks answer first) and shows the line
  diff; *Save* sends it as an update carrying the resource version the edit
  started from. If the object changed meanwhile the cluster refuses it and
  nothing is overwritten: *Reload and keep my edits* takes the newer object as
  the base, and the diff then shows what your text would undo of the other
  change. An object deleted and created again under the same name is refused
  too. Production clusters need *Allow changes…* first, as below, and Save says
  which cluster it writes to; the account's permission to update the object is
  asked of the cluster beforehand. Secrets (their values are never fetched in
  the clear) and Helm releases (Helm's own records) are not edited. An object
  that cannot be shown as YAML that reads back exactly the same is not offered
  for editing either, so an unchanged field is never rewritten.
- **Apply YAML** (in the sidebar and the palette): paste YAML or open a file of
  one or more objects (documents split by `---`, and the items of a `List`),
  pick the cluster and the namespace for objects that name none, and *Check*.
  Every object is tried in a dry run (server-side apply as the `orrery` field
  manager; nothing is stored, the cluster's validation, admission and
  permissions answer) and listed as *Create*, *Change* with the diff against the
  object on the cluster, *Unchanged*, or *Refused* with the cluster's reason.
  Namespaces and CustomResourceDefinitions go first; an object in a Namespace
  or of a kind the same file creates is marked as sent after it. Fields another
  manager owns (`kubectl`, a controller) are a *Conflict*, applied only after
  *Take over the fields and check again*. Nothing is sent before *Apply*, and
  never while an object is refused or in conflict. Objects that wait for the
  file's own Namespace or definition cannot be tried before it exists, so they
  are checked by the cluster only when sent; the first object refused while
  applying stops the rest, which are listed as not sent. *Apply* sends what was checked with the uid and resource version the
  check saw: an object changed or deleted meanwhile is refused, not changed in a
  way you did not see. Production clusters can be checked while read-only and
  need *Allow changes…* to apply. Secret values show as fingerprints in the
  diff, never in the clear.
- **Compare across clusters**: a *Compare* tab on detail pages while another cluster
  is connected shows the same object (kind, namespace, name) there, dev against
  prod, as a highlighted line diff of both YAMLs, long unchanged runs collapsed into
  "N unchanged lines" rows that open on click, with a summary ("3 changes",
  "Identical apart from status and metadata"). A picker chooses the other cluster
  (by default the first that has the object). Per-cluster noise is dropped first:
  status, server-set metadata (`managedFields`, `resourceVersion`, `uid`,
  `creationTimestamp`, `generation`, owner reference uids), kubectl's
  last-applied annotation, Deployment revision annotations, pod template hashes,
  volume binding annotations, a Service's cluster IPs and node ports (one list,
  `orrery_core::compare::NOISE`). Both sides are fetched again when either
  changes (at most every 2 s); runs you opened stay open while the text is the
  same. An object the other cluster lacks reads *Missing*, *Loading…*, *Not
  watched* or *Couldn't load* as elsewhere. A Secret's data is left out of the
  YAML and compared key by key instead (same, differs, only in one cluster), by
  fingerprints taken where it is fetched; its values are never shown.
- **Rollout history**: Deployments, StatefulSets and DaemonSets have a *Revisions*
  tab listing their ReplicaSets (by the `deployment.kubernetes.io/revision`
  annotation, each linked) or ControllerRevisions, newest first: revision, age,
  images, ready replicas, `kubernetes.io/change-cause`, which one is current, and
  what changed since the one before (images, env vars, resources, command and
  args, container order, other container and pod template fields). *Show diff* opens the pod
  template diff, normalised as in Compare. Revisions are fetched when the tab
  opens and again when the workload changes (at most every 2 s), not watched:
  they carry whole pod templates. Each revision but the current one offers *Roll
  back to this* (see Actions).
- **Actions**: the few changes Orrery makes, as buttons in a detail page's header
  (the Flux ones also on each Flux overview row, and all of them in the command palette):
  *Reconcile*, *Suspend* and *Resume* on Kustomizations, HelmReleases and Flux
  sources (as `flux reconcile`, `flux suspend` and `flux resume`: the
  `reconcile.fluxcd.io/requestedAt` annotation and `spec.suspend`; a suspended
  object offers only Resume), *Suspend* and *Resume* on CronJobs (`spec.suspend`;
  Jobs already running carry on, and a run missed while suspended may start at
  once on resume unless its `startingDeadlineSeconds` has passed), *Restart* on Deployments, StatefulSets and
  DaemonSets (as `kubectl rollout restart`: the pod template's
  `kubectl.kubernetes.io/restartedAt` annotation), *Scale* on Deployments and
  StatefulSets (`spec.replicas`, typed in the dialog from the current count, 0 to
  10000; zero turns the button red, Enter does not send, and the dialog warns
  that an autoscaler sets the count again), *Roll back to this* on a revision in the Revisions tab (as
  `kubectl rollout undo --to-revision`: a strategic merge patch that replaces the
  pod template whole with the revision's, without its `pod-template-hash` label;
  annotations such as `kubernetes.io/change-cause` are left as they are; greyed
  out on a paused Deployment and on an `OnDelete` workload, and on a revision with
  the current pod template, which kubectl skips), *Pause* and *Resume* on a
  Deployment's rollout (as `kubectl rollout pause` and `resume`: `spec.paused`),
  *Run now* on CronJobs (as `kubectl create job --from=cronjob/…`: a Job named
  `<cronjob>-manual-<random>` from the job template read fresh when sent, with the
  `cronjob.kubernetes.io/instantiate: manual` annotation and the CronJob as its
  owner, which blocks the CronJob's foreground deletion until the Job is gone; it
  runs even while the CronJob is suspended, and needs permission to read the
  CronJob and create Jobs), *Cordon* and *Uncordon* on nodes (as `kubectl cordon` and
  `uncordon`: `spec.unschedulable`; nothing is drained) and *Delete pod* on pods. Each
  asks first in a dialog that names the cluster, says what will happen (a pod
  nothing owns is gone for good; anything managing the object from Git may put it
  back) and shows the exact patch or delete; only a click on its button sends it. Each change is one request for that one object,
  sent with the field manager `orrery` and the object's uid as a guard: if the
  object was deleted and created again under the same name since the page loaded,
  nothing changes and the dialog's notification says so. The outcome appears as a
  notification (a refusal, such as missing RBAC permissions, shows the API server's
  reason and stays until dismissed), and every attempt and its result goes to the
  log file (`orrery::actions`). A button is greyed out, with the reason on hover,
  where the change would not do anything: Restart on a paused Deployment, or on a
  StatefulSet or DaemonSet whose update strategy is `OnDelete`; the Flux actions on
  an OCI HelmRepository (`type: oci`, which Flux never reconciles); any action while
  the cluster is not connected; and any action the user's account may not make
  ("Your account may not change deployments in payments"). Orrery asks the cluster
  (a SelfSubjectAccessReview for the verb, resource and namespace, as
  `kubectl auth can-i` does) when a button first shows, keeps the answer for five
  minutes and asks again after that, after any reconnect (also an automatic one, or
  a refreshed credential that may be another account) and 30 s after a check that
  failed; until the answer comes the button is enabled, and a refusal still reports
  itself. The cluster manager checks this again against the
  object as it is when the change is sent, so a Deployment paused while the dialog
  was open is refused. The delete dialog says, from the owner's current state,
  whether a new pod follows: a ReplicaSet, StatefulSet or DaemonSet makes one unless
  it is scaled to zero (an old ReplicaSet mid-rollout), a running Job makes one, a
  finished Job does not.
  Production contexts stay read-only, with the buttons greyed out, until *Allow
  changes…* is confirmed by typing the context name; that lasts until *Lock* (on
  every page of that cluster and on its hub card) or until Orrery quits, and is
  never saved. The cluster manager enforces this itself, not only the buttons. A
  context is production when a word of its name is `prod`, `production` or `prd`
  (words are split at anything but letters and digits, and a trailing number is
  ignored: `kind-orrery-prod`, `gke_acme_europe-west1_prd`, `…:cluster/payments-prod2`
  are; `nonprod`, `preprod` and `product-dev` are not). Set `ORRERY_PRODUCTION` to
  other comma-separated words to choose (`ORRERY_PRODUCTION=prod,live`), or to an
  empty value for none. Opening a shell counts as a change too (see below).
- **Logs**: follow, container picker (or all containers), previous instance, all
  replicas merged and colour-coded per pod, search, wrap, error lines highlighted.
  Search keeps lines that contain every word, in any order and ignoring case;
  `-word` drops lines that contain it, and `"quoted text"` (or `-"quoted text"`)
  matches a phrase with spaces. A quote inside a word is literal (`level":"error`),
  and a backslash makes the next character literal (`\-\-verbose`, `\"`). Matches
  are highlighted in each line (the level column when the match is the level word).
  Deployments, StatefulSets, DaemonSets, ReplicaSets, Jobs, CronJobs and Services have
  a *Logs* tab too: all their pods (up to 20) merged, with new pods picked up while
  following and deleted ones marked *gone*; a chip per pod hides or shows its lines.
- **Shell**: a pod's *Shell* tab opens bash (or `sh` where there is no bash) in
  one of its containers (app containers and native sidecars; a chip per container
  when there is a choice). The terminal is `alacritty_terminal`'s emulator drawn in
  the app: 256 and true colours, bold, italic, underline, wide characters, 10,000
  lines of scrollback (mouse wheel; full-screen programs such as `less` get arrow
  keys instead), and the size follows the view. Drag to select (double-click a
  word, triple-click a line); Ctrl+Shift+C / Ctrl+Shift+V copy and paste (⌘C / ⌘V
  on macOS, Shift+Insert pastes too), and pastes are bracketed when the shell asks,
  so a pasted block is not run line by line. Programs that copy with OSC 52 (vim,
  tmux) reach the clipboard; nothing in the container can read it. Alt+letter
  is Meta (Escape and the letter, for readline's word moves) on Linux and
  Windows; on macOS Option types the character your layout makes (`[`, `@`, `{`
  on German and other layouts) unless *Option as Meta* is switched on in the tab
  (or `ORRERY_OPTION_AS_META=1`; `0` turns Alt as Meta off elsewhere). AltGr
  always types its character. Dead keys, compose sequences and input methods
  work: ´ then e types é, and what is still being composed is shown underlined
  at the cursor until it is done. While the
  terminal has focus, Ctrl+K, Ctrl+[ ], Ctrl+Q, Ctrl+\\, F6 and Alt+←/→ go to the shell (the
  palette is still on the Search box). A shell can change anything in the
  container, so it is a change: production needs *Allow changes…* first (offered
  on the tab), the account must be allowed to `create pods/exec` (asked of the
  cluster), and locking production again closes open shells. The shell keeps
  running while you switch tabs; *Close* ends it, and when it ends the tab says
  how (an exit code, a broken connection, a container without a shell).
  Ctrl+Shift+F (⌘F on macOS) finds text in the screen and scrollback: every match
  is highlighted, Enter goes to the older one and Shift+Enter to the newer, the bar
  says *3 of 11*, and output that moves a match keeps it found. A pattern with a
  capital letter is case-sensitive. Programs that ask for the mouse (vim with
  `mouse=a`, htop, tmux, mc) get clicks, drags and the wheel (SGR or the original
  encoding, as asked); hold Shift to select text instead.
  *Debug container…* adds an ephemeral container to the pod, for images without a
  shell (distroless): it runs `sh` from an image you pick (`busybox:1.37` by
  default), sees the chosen container's processes (`ps` shows the application),
  and opens in the tab once it runs; a failed pull or start is said in the tab.
  Closing the view leaves its shell running, and *Reattach* opens it again
  (`exit` ends it). Ephemeral containers cannot be removed, so it stays in the
  pod, stopped once its shell exits, until the pod is replaced. It is a change: production needs
  *Allow changes…*, and the account must be allowed to `patch
  pods/ephemeralcontainers` and `create pods/attach`.
- **Port forwarding**: the pod's *Ports* card lists the TCP ports its containers
  declare, each with *Forward*, and *…* to choose the local port. A Service's
  *Ports* card forwards its TCP ports: each connection goes to a ready pod behind
  it (read from its EndpointSlices, on the target port the Service names), and the
  forward says *via* which pod. A forward listens on 127.0.0.1 only, on the pod's
  port number when that is free (else any free port), and shows its address, open
  connections and the last connection's failure (nothing listening, pod gone),
  with *Open* (in the browser), *Copy* and *Stop*. Forwards run until stopped or
  Orrery quits, wherever you browse; *Connections* lists all of them. Forwarding
  changes nothing in the cluster, so production does not need *Allow changes*,
  but the account must be allowed to `create pods/portforward` (and, for a
  Service, to `get` it and `list` EndpointSlices). Each connection uses the
  cluster's current credentials, so a forward keeps working after a reconnect or
  sign-in. *Restore at start* (on the Connections page's Port forwards card)
  remembers the forwards you start, with their local ports, and starts them again
  the next time Orrery opens, as each cluster connects (for up to two minutes);
  one that cannot come back (the port is taken, the cluster stays offline) is
  listed on the card with the reason. It
  is kept in `forwards.json` in Orrery's configuration folder
  (`~/.config/orrery`, `~/Library/Application Support/Orrery`, `%APPDATA%\Orrery`,
  or `ORRERY_CONFIG_DIR`): contexts, names and port numbers, nothing secret.
- **Health**: per-cluster pod status, nodes ready, warning events (1 h), CPU/memory
  used vs allocatable with a requested marker and, once nodes are polled, a
  15-minute sparkline of the cluster's summed node usage (a node missing from one
  poll counts with its last reading, so the line does not dip); pod status by namespace (by cluster or
  combined); a "Needs attention" list ranked by severity.
- **Split view**: Ctrl+\\ (⌘\\ on macOS), or *Split view* in the palette, shows
  the page twice side by side, each pane with its own history and state (an
  object's tab is remembered per pane): logs beside a pod's shell, a list beside
  the object opened from it, or the same Deployment in two clusters. Ctrl+Enter
  (⌘↵) in the palette opens a page in the other pane (splitting first when
  needed). The pane you last clicked in is the active one, marked in its header:
  the sidebar, the palette, back and forward and the window title follow it, and
  F6 switches to the other. In a pod's shell F6 (and Ctrl+\\ on Linux and
  Windows) belongs to the shell: click outside it, or use *Switch to the other
  pane* in the palette. Drag the divider to share the width differently; a narrow
  pane wraps its tabs and gives a pod's logs the whole width. ✕ in a pane's
  header (or *Close this pane* in the palette) closes it, ending a shell open in
  it; a key alone never does. Ctrl+click (⌘-click) on a link (a list row, an
  owner, a graph node, a sidebar item, a cluster's *Open*) opens it in the other
  pane. Each pane has its own cluster scope (a new pane starts with the one it
  was split from); the scope menu in the sidebar is the active pane's. The panes,
  the page each shows and its scope come back when Orrery starts (kept in
  `layout.json` in the configuration folder, below; an object on a context that
  is gone, or a custom resource, comes back as the cluster hub).
- **Command palette** (Ctrl+K / ⌘K): fuzzy search over resources in every connected
  cluster plus commands; clusters that could not be searched are listed with the reason.
  Whichever group has the better best match is listed first, so Enter opens it:
  `go to health` is the Health page, not a name that happens to contain those
  letters in order; on a tie, and always for an exact name, resources come first.
  The highlighted entry stays highlighted while the results update.
  Workloads, networking, config, nodes, namespaces and Helm releases (by release name,
  newest revision) are always searched; other kinds (RBAC, storage, custom resources,
  ...) are searched once a table has loaded them, without starting extra watches.
  The open object's actions are commands too, and a query that starts with an action
  lists what it can be made on across clusters: `restart pay`, `scale web`,
  `pause web`, `run now backup` (or `run backup`), `cordon worker-2`,
  `reconcile apps`, `delete pod web` (or `delete web`); the Flux kinds are watched for it where served.
  Those that cannot be made now are listed last with the reason. A verb alone
  (`run`, `pause`) still searches resources, as it may begin a name. Each opens the same
  confirmation dialog as its button. *Allow changes to production* and *Lock
  production* are commands for every production cluster.

Out of scope for v0.1 (designed for, not built): Helm repositories (they live in the local Helm config, not
the cluster), the Tailscale / NetBird / Cloudflare providers, plugins.

## Install

Release builds are attached to the repository's GitHub Releases (see
[Releasing](#releasing)). None are signed yet.

| Platform | File | Notes |
| --- | --- | --- |
| Windows 10/11 (x64) | `Orrery-<version>-windows-x64.msi` | Installs for the current user, no administrator rights: `%LOCALAPPDATA%\Programs\Orrery`, a Start menu entry, removable in Settings › Apps; a newer version replaces the older one. SmartScreen warns until the build is signed (*More info › Run anyway*). The `.zip` holds the bare `orrery.exe`. |
| macOS 11+ (Apple Silicon) | `Orrery-<version>-macos-arm64.dmg` | Drag Orrery to Applications. Not notarized yet: the first launch is blocked until it is allowed in System Settings › Privacy & Security › *Open Anyway*. |
| Ubuntu 22.04+, Debian 12+ | `orrery_<version>-1_amd64.deb` | `sudo apt install ./orrery_<version>-1_amd64.deb` |
| Fedora 36+ | `orrery-<version>-1.x86_64.rpm` | `sudo dnf install ./orrery-<version>-1.x86_64.rpm` |
| Other Linux (x86_64, glibc 2.35+) | `orrery-<version>-linux-x86_64.tar.gz` | The binary, a `.desktop` file and the icon. Needs Vulkan or EGL, libxkbcommon and libxcb. |

Started from the Finder or the Dock, the macOS app takes the environment of the login
shell (`$SHELL -l -i`, at most 5 s) so that exec credential plugins installed with
Homebrew and a `KUBECONFIG` set in `~/.zprofile` or `~/.zshrc` are found, as in a
terminal. Started from a terminal it uses the terminal's environment.

## Build and run

Requirements: Rust 1.95+ (tested with 1.100). On Linux also:

```bash
sudo apt-get install -y libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libasound2-dev libvulkan1
```

```bash
cargo run --release
```

Orrery reads `~/.kube/config`, or every file listed in `KUBECONFIG` (merged like
kubectl). Exec credential plugins (aws, gcloud, kubelogin) run as they do for kubectl;
Orrery never writes tokens to disk.

Logs go to stderr and to a file without colour codes: connection states, watch
errors and any panic with its location. Orrery logs no credentials itself, but an
error from a failing exec credential plugin is logged as the plugin reported it.

| Platform | Log folder |
|---|---|
| macOS | `~/Library/Logs/Orrery/` |
| Windows | `%LOCALAPPDATA%\Orrery\logs\` |
| Linux | `$XDG_STATE_HOME/orrery/` (default `~/.local/state/orrery/`) |

`ORRERY_LOG_DIR` sets another folder, `RUST_LOG` the level (default
`orrery=info,orrery_kube=info,warn`). Each launch starts a new `orrery.log` and keeps
the five before it as `orrery.log.1` (newest) to `.5`; a file rolls over at 4 MB and
an event longer than 16 KB is cut, so one copy's files stay under 24 MB. A second copy
of Orrery running at the same time writes `orrery-2.log` (a third `orrery-3.log`)
instead of rolling over the first one's file. If the file cannot be written, Orrery
says so on stderr and tries again every 30 s. On Windows a console window still opens
next to the app; hiding it would make exec credential plugins (aws, kubelogin) flash
their own console windows.

Orrery draws its own title bar in the app's colours, with the window buttons on
Windows and Linux and the traffic lights on macOS. The Windows build carries the Orrery
icon for Explorer, the taskbar and Alt+Tab (`crates/orrery-app/build.rs` embeds
`assets/orrery.ico` when building with the MSVC toolchain, the Rust default on Windows).

Keyboard: Ctrl+K / ⌘K palette, Alt+←/→ or Ctrl/⌘+[ ] back and forward, Ctrl/⌘+\\ split
view, F6 the other pane, Esc closes the palette.
In a pod's shell those keys (except ⌘ ones on macOS) go to the shell; see *Shell* above.

## Releasing

`.github/workflows/release.yml` builds the installers. Pushing a tag that matches the
version in `Cargo.toml` (`[workspace.package]`) builds them and attaches them, with a
`SHA256SUMS` file, to a draft GitHub Release to check and publish by hand:

```bash
git tag v0.1.0 && git push origin v0.1.0
```

Run from the Actions tab instead (*Run workflow*), it is a dry run: the same files as
one workflow artifact, no release. The version must be plain `x.y.z` (MSI and RPM
versions take no pre-release suffix).

- Windows: `cargo build` on `windows-2022`, then WiX 5 with `packaging/windows/orrery.wxs`.
  `build.rs` puts the icon and the version (publisher: the first of the workspace
  `authors`) into `orrery.exe`.
- macOS: `macos-15` (Apple Silicon); `packaging/macos/make-dmg.sh` makes `Orrery.app`
  (`Info.plist`, `Orrery.icns`, ad-hoc signature) and the disk image.
- Linux: built in an `ubuntu:22.04` container for glibc 2.35, packaged with `cargo-deb`
  and `cargo-generate-rpm` from the metadata in `crates/orrery-app/Cargo.toml`, with the
  `.desktop` file and icons from `packaging/linux`. Vulkan or EGL and Wayland are
  loaded at run time, so the packages name them by hand.

Release binaries have their symbols stripped; a panic still logs its file and line.
Signing (Azure Artifact Signing for Windows, Developer ID and notarization for macOS)
is not set up yet.

The icons in `packaging/` are the logo (`crates/orrery-app/assets/icons/orrery-logo.svg`)
rendered at each size; the macOS one has the usual margin around it.

## Architecture

```
crates/
  orrery-app      GPUI / gpui-kit views only (no kube-rs imports)
  orrery-core     domain types, shared Store, view models (filter/sort, gauges, health, search, logs)
  orrery-kube     ClusterManager + one ClusterSession per context: client, discovery,
                  lazy watches, metrics poller, logs, shells and port-forwards
                  (kube-rs + tokio)
  orrery-connect  ConnectionProvider trait + Direct provider
```

- Every context is an independent `ClusterSession` with its own kube-rs `Client`,
  auth, TLS and `ConnectionProvider`; a slow or failing cluster only affects its own
  state and rows.
- Watchers write compact summaries into one `Store` keyed by
  `(cluster, kind, namespace, name)`; views are scoped to a set of clusters, so the
  single-cluster and combined views are the same code.
- Watches are lazy: a view declares the kinds it shows; a watch stops after 5 minutes
  without a visible view. A page whose kinds depend on objects (a Kustomization's
  inventory, the Flux objects nested below it) declares them again as soon as those
  objects load or change, not only on its 30 s keep-alive. ConfigMaps and Secrets
  use metadata-only watches.
- Graphs, the "why it's not ready" card and the Flux overview are built on a
  background thread; the page shows the last result until the next one is ready.
- Initial loads are shown as they arrive (each chunk goes into the store at once;
  objects missing from a reload are pruned when it completes). Where the API server
  supports streaming lists (probed per cluster in the background; Kubernetes 1.34 does),
  the initial load is one watch stream instead of paged lists.
  `ORRERY_INITIAL_LIST=paged|streaming` overrides the probe.
- Discovery runs per cluster. Flux CRD versions and metrics.k8s.io are found before
  a cluster goes live; custom API groups (one request per group) are discovered in
  the background right after, so many operators do not delay *Live*.
  Kinds without a dedicated summary (most of the newer tables and all custom
  resources) are watched as dynamic objects and reduced to a generic row: a status
  and a few typed fields per kind (`orrery_core::generic`).
- All I/O runs on a tokio runtime owned by `ClusterManager`. The UI awaits
  runtime-agnostic watch channels on the GPUI executor and coalesces store changes
  to one update per frame; it never awaits a network call.
- A shell is one exec stream (`orrery_kube::exec`) whose bytes the app feeds to
  an `alacritty_terminal` grid (`orrery-app/src/terminal.rs`); typed bytes are
  written on their own task, so a large paste cannot stall the output. Port-forwards
  (`orrery_kube::forward`) belong to the `ClusterManager`, not to a page.
- kube-rs always takes its proxy from the session's `ConnectionProvider`
  (`proxy_url()`); `Direct` returns none. Future providers only need to expose a
  local SOCKS5 or HTTP proxy.

See [PLAN.md](PLAN.md) for the plan, key types and measured results.

## Development clusters

`scripts/dev-cluster.sh` creates two kind clusters (`kind-orrery-dev`,
`kind-orrery-prod`) with sample workloads: healthy deployments, a crash-looping
deployment in each cluster, a pod near its memory limit, an OOM-killed pod, a pending
pod, a job, a cron job, services, an ingress, config maps, a secret and Flux
HelmReleases (one failed). `scripts/manifests/extras.yaml` adds volume claims (one
pending), an autoscaler, disruption budgets, network policies, RBAC objects, a priority
class, a webhook, Helm release Secrets and cert-manager-like CRDs with custom resources.
It also installs metrics-server.

```bash
scripts/dev-cluster.sh up
```

```bash
cargo run --release
```

Extras:

- `scripts/dev-cluster.sh demo-kubeconfig` writes `scripts/.demo-kubeconfig.yaml`
  with an offline and an auth-expired context;
  run with `KUBECONFIG=~/.kube/config:scripts/.demo-kubeconfig.yaml`.
- `scripts/dev-cluster.sh fake-metrics` serves metrics.k8s.io from the host
  (`scripts/fake-metrics.py`) where metrics-server's image cannot be pulled.
- `scripts/manifests/log-flood.yaml` produces ~5,000 log lines per second.
- `scripts/screenshot.sh out.png [wait] [xdotool commands…]` renders the app under Xvfb.

The script works on cgroup v1 hosts and without Docker Hub access (sample pods use
the busybox kind preloads on every node).

## Tests

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

Unit tests cover split panes (each pane's own history, opening beside, closing,
the width kept in bounds, the saved layout read back and what it cannot read), the store, filtering and sorting, status tabs, gauge colour rules,
quantities, health ranking, the log buffer, the log file (folder per platform, size cap, roll-over, copies running at once, retry after a failure, file modes), the Windows resource file (icon and version layout), the macOS login shell environment (startup noise, time limit), log search (words, exclusions, phrases, highlights) and which pods a page's logs show, fuzzy search, YAML output, YAML editing (what the editor hides and sends back, a renamed or moved object refused, YAML 1.2 values, and thousands of generated strings read back exactly as shown), applying files (documents and Lists read, objects without a name or twice refused, Namespaces and definitions first, the default namespace only for namespaced kinds, the checked uid and version sent, Secret values never in the diff), kubeconfig and
context parsing (multiple files, merge order), object conversion (including the
generic kinds, Helm releases and CRD printer columns), the JSONPath subset, the custom
kind registry and navigation, and the resource graphs: the Flux tree and layout,
groups, nested objects, causes, loading state and the Flux overview rows, and the
workload, Service and Ingress graphs (references, StatefulSet claims, Services in
front, Ingress backends, a pod's owners, a node's pods under their workloads), the cluster usage history, when derived views rebuild in the background and when
pages declare their watches again, and usage history (the window, polls too close
together, a workload summing replaced pods and its bounds, gaps in polling), the
line diff (minimal against a reference LCS on random texts, collapsed rows,
thousands of lines), what comparing across clusters ignores and how Secret keys
compare without their values, rollout history (ordering, templates from
ReplicaSets and ControllerRevisions, which revision is current, what changed), and
the actions (which objects offer which and when one is greyed out, the exact
patches with their uid guard, what the dialog shows per pod owner and its state,
OCI Helm repositories, which context names are production and `ORRERY_PRODUCTION`,
the production unlock, paused Deployments and `OnDelete` updates read from the
cluster, palette queries that start with an action, when commands are listed above
resources, how long the cluster's answer on permissions is kept and when it is asked
again) with RFC 3339 timestamps, and the shell and forwards: the bytes each key
sends (application cursor mode, modifiers, Option and AltGr characters against
Alt as Meta, the default per platform, which keys' text each platform's text
input delivers instead, so none is typed twice), bracketed paste, the
terminal palette, what the screen is drawn from (runs, backgrounds, the cursor,
wide characters, scrollback), how a shell's end is explained, mouse reports per
mode and encoding, finding through the scrollback (stepping, the count, a match
moved by output found again, highlights), debug container names and when one runs
or why it failed, which debug containers can be attached to again, which ports can be forwarded and which containers serve, the
pod a Service's connection goes to, local port input, and saved forwards (the
file, the configuration folder per platform).

Integration tests run against the kind clusters (sessions and discovery, combined
pod watch with problem pods, watch latency, log streaming across replicas, Secret
redaction and fingerprinting for Compare, a Deployment's revisions, offline and auth-expired contexts, generic kinds, Helm releases and custom
resource discovery with printer columns, and the actions: restart, delete pod,
Flux reconcile, suspend and resume, scale (to zero, and refused without a count),
a roll back to revision 1 after a template change, CronJob suspend and resume
without a Flux annotation, pause and resume of a rollout, Run now on a suspended
CronJob (the Job's name, annotation and owner; a stale uid creates nothing), cordon
and uncordon, a stale uid refused for each kind of request,
a restart refused when the Deployment was paused after the dialog took its copy,
a production cluster refused until changes are allowed and again once locked,
YAML edits (a dry run that stores nothing and reports what the cluster refuses,
a save, the same edit again refused as stale, an object created again refused,
production and Secrets refused), applying a file (Namespace and definition
first, objects that wait for them, unchanged when applied again, a diff without
Secret values, a conflict with another field manager taken over only when asked,
an object changed or deleted after the check refused and stopping the rest, the
same object twice once its namespace is filled in, an unknown kind and an
invalid object refused, production checked but not applied), and a shell and port-forwards: what is typed runs at the size asked for and follows
a resize, the exit code, a production shell refused, a forward answered through
CoreDNS, a taken local port, the pod's port number used when free, a refused port
reported, and the listener closed on stop; a debug container in CoreDNS (which
has no shell) seeing its process, refused in production and with a bad image,
and its shell still running after the view is closed, attached to again and
ended with `exit`; and
forwards to Services through a ready pod, with a missing port reported):

```bash
cargo test -p orrery-kube --test kind -- --ignored --test-threads=1
```

CI (`.github/workflows/ci.yml`, started manually from the Actions tab) lints and tests
on Linux, macOS and Windows and runs the integration tests against kind on Linux; the
release workflow's dry run builds the release binaries and installers. A newer run of
either on the same branch cancels the one still going. The workflows use GitHub's
preinstalled rustup with the stable toolchain, and their actions are pinned to commit
SHAs. `renovate.json` keeps those pins, the Rust crates and the release packaging
tools up to date once the [Renovate app](https://github.com/apps/renovate) is
installed on the repository; it leaves the Ubuntu 22.04 container of the Linux
packages alone.

## Performance

Measured on the development VM (4 vCPU, no GPU: Xvfb with Mesa lavapipe software
Vulkan), release build. Numbers that depend on the renderer are marked.

| Target | Result |
| --- | --- |
| Cold start to cluster list < 1 s | **134–157 ms** to the first frame with the cluster list; all clusters live at ~200 ms |
| Idle memory, 1 cluster < 100 MB | Orrery's own memory: **42–53 MB** anonymous (heap 24 MB), **69 MB** private dirty. Total RSS is 185–200 MB here, of which ~90 MB is the software Vulkan stack (libLLVM 56 MB, lavapipe 7.5 MB, 27 MB shared framebuffers) and 42 MB mapped binary code. Not yet measured on GPU hardware. |
| 10,000-row pods table without dropped frames | Query + sort of 10k pods: **10 ms**; filter / tab: 5–6 ms; palette search over 10k: 8 ms. Rebuilds of tables over 2,000 rows are throttled to 10/s. Scrolling 10k rows: frame intervals identical to idle (p50 48 ms, p99 ≤ 55 ms) — the software renderer caps this VM at ~20 fps, so 60/120 Hz needs verifying on GPU hardware. |
| Logs at 5,000 lines/s without stalls | Followed a pod at **4,400–4,700 lines/s**: UI poll cost ~2 ms per second, 50,000-line ring buffer, frame intervals unchanged from idle. |
| Time to first rows | 3,021 ConfigMaps on kind: first rows after **3.5–4.4 ms** (streaming) or 10–11 ms (paged), complete after 50–70 ms; before progressive loading, rows appeared only when complete. On remote or large clusters the gap between first rows and complete is seconds. |
| Graphs, causes and the Flux overview on a large cluster | Synthetic cluster with 10,000 pods, 300 Deployments, 40 namespaces and 82 Flux objects: a workload's, Service's or Ingress's graph **4–5 ms**, a team Kustomization's 6–10 ms, the root Kustomization above all 40 (21,600 nodes when fully open) 55–75 ms for the graph and 75–100 ms for its causes; the Flux overview, which walks every object's graph, ~400 ms. All of these build on a background thread (at most once a second while the store changes) and the page keeps showing the last result, so none of it costs the UI a frame. A workload's pods for the Logs tab: < 1 ms. |
| Usage history on a large cluster | Same cluster: recording a poll of 10,000 pods into the history **~5 ms** (on the poller's thread), a workload's summed 15 minutes 0.2 ms; a full window is ~10 MB. |
| Watch event to screen < 100 ms | API write → watch → store: **median 3.6 ms** (5 samples, kind); the UI adds at most one 16 ms coalescing frame. |

Reproduce: `ORRERY_SYNTHETIC_PODS=10000` adds a synthetic 10k-pod cluster (with the
Deployments, Services, Ingresses and Flux objects above, pod metrics that
change every 15 s, and three revisions on every tenth Deployment),
`ORRERY_FRAME_STATS=1` logs frame-interval percentiles, and
`RUST_LOG=orrery::perf=debug` logs startup timings, log throughput and graph build times.
`cargo test --release -p orrery-kube --lib synthetic::tests::query_10k -- --ignored --nocapture`
prints the query timings,
`cargo test --release -p orrery-kube --lib synthetic::tests::graphs_10k -- --ignored --nocapture`
the graph, causes, Flux overview and usage history timings, and
`ORRERY_INITIAL_LIST=streaming cargo test --release -p orrery-kube --test kind initial_load_timing -- --ignored --nocapture`
the initial load timings (it creates 3,000 ConfigMaps in `orrery-bulk` once).

## Licenses

Apache-2.0. Bundled fonts: Inter and JetBrains Mono (SIL Open Font License, see
`crates/orrery-app/assets/fonts`). Icons: Lucide via gpui-kit (ISC; licence in
`crates/orrery-app/assets/icons/Lucide-LICENSE.txt`), and the Kubernetes
community resource icons (Apache-2.0, recoloured; see
`crates/orrery-app/assets/icons/k8s`).

`LICENSE`, `packaging/THIRD-PARTY-NOTICES.txt` (the licence of each bundled
font and icon set, word for word) and `RUST-NOTICES.txt` (the licences of the
Rust crates compiled in, with each crate's source) ship in every package: in
`/usr/share/doc/orrery` (deb), `/usr/share/licenses/orrery` (rpm), beside the
binary (tar.gz, zip and the Windows install folder) and in
`Orrery.app/Contents/Resources` (macOS). A test fails if the notices fall out of
step with the licence files in `crates/orrery-app/assets`. The release workflow
generates `RUST-NOTICES.txt` with [cargo-about](https://github.com/EmbarkStudios/cargo-about)
from `packaging/about.toml`, which lists the licences accepted; a crate under
any other licence stops the release. To build packages locally, generate it first:

```bash
cargo install --locked cargo-about@0.9.3 --features cli
cargo about generate -c packaging/about.toml -m crates/orrery-app/Cargo.toml packaging/about.hbs -o target/RUST-NOTICES.txt
```
