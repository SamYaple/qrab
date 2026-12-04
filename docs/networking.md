# Guest networking

A VM has no network interface unless `spec.nics` names one. Each guest NIC is
a kernel tap with vhost-net in its own restricted **anchor Pod**,
`<vm>-nic-<name>-<node>`, on the VM Pod's node. The anchor's IP is the NIC's
stable address and the guest's address on that NIC, its Cilium identity is
the NIC's identity, and its labels carry the NIC's security groups. Guest
traffic never enters the VM Pod's network namespace.

```yaml
spec:
  nics:                       # at most 4, names unique
  - name: lan                 # DNS label, 1..15 characters
    securityGroups: [web, ssh]   # at most 8 DNS labels
```

Guest NICs work with either accelerator (vhost-net also runs under TCG).
They need [stable addresses](#stable-addresses) (`QRAB_NIC_ADDRESS_RANGE`;
without it a VM with NICs is `Blocked` with reason `InvalidSpec`),
qrab-node-agent on the VM Pod's node and Cilium as the cluster's CNI
([Cilium requirements](#cilium-requirements)).
The operator bundle's component `contrib/kubernetes/operator/nics` sets the
range and adds the NIC policies; [operator.md](operator.md#guest-nics) shows
how to install it and the node agent.
Calico is not supported yet. A VM without NICs, with either accelerator, runs
on any CNI.

## Cilium requirements

Guest NICs use these Cilium features:

- Multi-pool IPAM (`ipam.mode: multi-pool`) with the `CiliumPodIPPool` CRD.
  Each NIC's anchor is pinned to its one-address pool with
  `ipam.cilium.io/ip-pool` and `ipam.cilium.io/require-pool-match`.
- `ipam.cilium.io/skip-masquerade` on each pool ([Guest egress](#guest-egress)).
  With `QRAB_NIC_MASQUERADE=true`, the default, pools carry `"false"` and
  Cilium masquerades guest traffic leaving the cluster as the node's IP,
  which any network that routes node addresses carries. With
  `QRAB_NIC_MASQUERADE=false` pools carry `"true"` and guests keep their own
  address. That needs Cilium's eBPF masquerading (`bpf.masquerade: true`),
  which honours the annotation, and a network beyond the cluster that routes
  the NIC range back to the nodes for guests to reach anything outside it.
- `CiliumNetworkPolicy` for [security groups](#security-groups) and the
  default-deny baseline.
- Reachability of each NIC's /32 between nodes. Any of these works:
  Cilium native routing with `autoDirectNodeRoutes: true` (nodes on one L2
  network), the Cilium BGP control plane advertising the `qrab-nic-*` pools,
  or `QRAB_NIC_ROUTES=frr` with frr-k8s, which announces each /32 from its
  node as in [Stable addresses](#stable-addresses).

qrab is tested with Cilium 1.20.2; older releases are untested.

`QRAB_NIC_ROUTES` on the operator selects who makes the /32s reachable:
`cilium` (the default) leaves it to the cluster's Cilium routing, native or
BGP, and qrab announces nothing; `frr` has the operator announce each /32
through frr-k8s. Any other value stops the operator at startup.

## Why a Pod per NIC

- **The VM Pod's namespace stays private.** Guest traffic never enters it, so
  policies selecting the VM Pod never have to treat guest traffic and the VM
  Pod's own traffic as one identity.
- **Each anchor gets an independent Cilium endpoint.** qrab uses a separate
  primary CNI attachment and network namespace for each guest NIC. A tap in
  the VM Pod's namespace would share that Pod's endpoint, identity and
  loopback. The anchor instead gets its own endpoint, identity and address,
  which the cluster routes to the anchor's node
  ([Cilium requirements](#cilium-requirements)).
  qrab needs no OVN, Multus or second CNI.
- **The `qrab` namespace enforces Pod Security restricted** (the install in
  [operator.md](operator.md#create-a-vm) labels it). Neither the VM Pod nor
  the anchor gets a hostPath, an added capability or a tun device. The
  privileged per-node agent qrab-node-agent builds the tap in the anchor's
  network namespace and hands its descriptors to the VM's manager, which
  never opens `/dev/net/tun` or `/dev/vhost-net` itself.

## Data path

```
guest virtio-net
  → vhost-net (the queues qrab-node-agent handed to the VM Pod's QEMU)
  → tap qt… in the anchor Pod's network namespace
  → the anchor's routes (the guest's /32 points at the tap)
  → Cilium (anchor identity and policies)
  → the NIC's /32, routed to the anchor's node (its stable address)
```

QEMU gets `-netdev tap,fds=…,vhost=on,vhostfds=…` with one queue per vCPU (at
most 8) and a `virtio-net-pci` device without an option ROM (`romfile=`), so it
never enters the boot order. Details are in [Tap datapath](#tap-datapath).

The guest's gateway is the fixed link-local `169.254.1.1` on every node. It is
the tap's own address, so the anchor answers ARP for it and routes through it.
DNS sent to `169.254.1.1` is redirected to the anchor's resolver with
nftables. Outbound connections from the guest leave from the NIC's address,
and Cilium delivers traffic for that address to the anchor, which forwards it
to the tap.

The VM's NoCloud seed carries the configuration statically: each NIC is
matched by MAC, gets the NIC's address as a /32, a default route `on-link` via
`169.254.1.1`, and nameserver `169.254.1.1`. A VM with NICs gets a seed even
without `spec.cloudInit`. For guests that ignore the seed's network config
(CirrOS runs dhcpcd), qrab-node-agent answers DHCP on each tap with the same
contract as a static lease: only the guest's MAC, the NIC's /32, the gateway
as a classless static route (option 121) and as router, the tap's MTU, and DNS
`169.254.1.1` when the anchor's resolv.conf names an IPv4 nameserver.

## Security groups

Each entry in `securityGroups` becomes the label
`sg.qrab.dev/<group>: ""` on the anchor Pod. Security-group rules
are ordinary CiliumNetworkPolicies selecting those labels:

```yaml
apiVersion: cilium.io/v2
kind: CiliumNetworkPolicy
metadata:
  name: sg-web
  namespace: qrab
spec:
  endpointSelector:
    matchLabels:
      sg.qrab.dev/web: ""
  ingress:
  - fromEntities: [world, cluster]
    toPorts:
    - ports:
      - {port: '80', protocol: TCP}
      - {port: '443', protocol: TCP}
  egress:
  - toEntities: [world]
```

Changing a NIC's `securityGroups` patches the anchor's labels in place. Cilium
recomputes its identity; the guest, its address and the VM Pod are untouched.

### Default-deny baseline

The operator bundle's NIC component (`contrib/kubernetes/operator/nics`)
installs `qrab-guest-nic-default-deny` for every guest NIC anchor in the
managed namespace. It allows neither ingress nor egress.
Use explicit Cilium security-group policies to grant the intended traffic.
The baseline selects only NIC anchors and leaves the VM Pod alone.

DNS needs a rule too: the anchor redirects the guest's DNS to the cluster's
DNS service ([Data path](#data-path)), so a group whose guests resolve names
admits kube-dns. With this policy, NICs in group `dns` can resolve names:

```yaml
apiVersion: cilium.io/v2
kind: CiliumNetworkPolicy
metadata:
  name: sg-dns
  namespace: qrab
spec:
  endpointSelector:
    matchLabels:
      sg.qrab.dev/dns: ""
  egress:
  - toEndpoints:
    - matchLabels:
        k8s:io.kubernetes.pod.namespace: kube-system
        k8s-app: kube-dns
    toPorts:
    - ports:
      - {port: '53', protocol: ANY}
```

Anchors are labelled `app.kubernetes.io/component: vm-nic` and share
`app.kubernetes.io/instance: <vm>` with their VM Pod. A Service or policy meant
for the VM Pod must therefore also select `app.kubernetes.io/component: vm`,
so that anchors never receive the VM Pod's traffic.

## Addresses and replacement

- **Deterministic MACs.** The guest MAC is `02:` followed by five bytes of
  SHA-256 over the VM UID and NIC name. It is unicast and locally
  administered. QEMU uses it, and qrab-node-agent installs a permanent
  neighbour entry for it in the anchor.
- **Ordering.** The operator claims each NIC's stable address first and
  renders the VM's manager config with `nics: [{id, mac}]` and the seed. The
  VM Pod does not wait for anchors: once it is scheduled, each NIC's anchor
  is created on its node, and the manager starts QEMU only after
  qrab-node-agent has plumbed every NIC. `status.nics` lists each NIC's
  `name`, `mac`, `podName`, `ip`, `address` and `ready` (the anchor's
  readiness gate).
- **Replacing an anchor.** Anchors hold no VM state, so a missing or Failed
  anchor is recreated on the VM Pod's node with the same address. A VM Pod on
  another node gets new anchors there. The running manager notices the new
  anchor (qrab-node-agent's `probe` returns a different opaque attachment token)
  and re-plugs the NIC with the new tap's queues
  ([Hot-attach](#hot-attach-and-detach)); the guest sees the NIC leave and
  return. The token includes the held network namespace's device/inode as
  well as the Pod UID: recreating a sandbox within the same Pod also causes
  recovery. qrab-node-agent checks that its held process still occupies that
  namespace, invalidates stale readiness, replumbs the replacement and
  restarts its namespace-bound DHCP responder. QEMU releases the old backend
  before asking for new queues; its VM identity, configured MAC and root
  port stay the same. A qrab-node-agent restart observing the same namespace
  returns the same token and does not by itself require a NIC replug.
- **While the VM is off.** Existing anchors are left in place while
  `running: false`, and the NICs keep their addresses.
- **Removal.** Removing a NIC deletes its anchor, then releases its address.
  Deleting the VM stops its anchors first, then releases their addresses.

## Stable addresses

With `QRAB_NIC_ADDRESS_RANGE` set (the NIC component sets
`10.244.128.0/17`), each NIC keeps one address for its whole life, on
whichever node its anchor runs. Guest NICs require it.

Keep the range out of Cilium's default pool, so that no other Pod is given an
address from it. With Cilium's Helm chart, for example, these values leave
`10.244.128.0/17` to the NICs on a cluster whose Pods would otherwise use
`10.244.0.0/16` (kind's default):

```yaml
ipam:
  mode: multi-pool
  operator:
    autoCreateCiliumPodIPPools:
      default:
        ipv4:
          cidrs: [10.244.0.0/17]
          maskSize: 24
```

[operator.md](operator.md#guest-nics) shows how a site sets another range.
The operator then works in five steps:

1. **Claim.** The operator creates a cluster-scoped Cilium multi-pool
   `CiliumPodIPPool` named `qrab-nic-<a>-<b>-<c>-<d>` that holds only that /32
   (`maskSize: 32`). The name is the address, so `create` is the atomic claim:
   `AlreadyExists` means another NIC has it and the next free address is
   tried. Pools carry the labels `app.kubernetes.io/name: qrab`,
   `app.kubernetes.io/component: vm-nic-address`, `qrab.dev/owner-uid` and
   `qrab.dev/nic`, the annotation `qrab.dev/vm: <namespace>/<vm>` and the
   finalizer `qrab.dev/nic-address`; the VM carries the same finalizer from
   before its first claim. `status.nics[].address` shows the address.
2. **Pin.** The anchor is annotated `ipam.cilium.io/ip-pool: <pool>` and
   `ipam.cilium.io/require-pool-match: "true"`, so Cilium gives it exactly that
   address. The guest's static NoCloud network-config therefore never goes
   stale. NIC pools are never listed in Cilium's `multiPoolPreAllocation`.
3. **Announce** (with `QRAB_NIC_ROUTES=frr`, see
   [Cilium requirements](#cilium-requirements)). While a Pod holds the
   address, an `FRRConfiguration` of the same name in the operator's
   `QRAB_FRR_NAMESPACE` (`frr-k8s-system` by default) selects that Pod's node
   and announces the /32 to the node's BGP neighbors. The operator copies the
   ASN (and VRF) and the neighbors from the node's base configuration in that
   namespace, the one labelled `qrab.dev/nic-route-base: "true"` whose
   `matchLabels` select the node; frr-k8s merges the two. A base must select
   its nodes by `matchLabels` only and declare exactly one router, or the
   NIC's address is not announced. The route follows the Pod when it moves
   and is withdrawn while no Pod holds the address. Configure the node mesh
   and the upstream router to accept only /32s from the NIC range.
4. **Fence.** A pool stays allocated to the CiliumNode that last used it until
   that node's agent frees it. If that Node is gone or not Ready and no Pod of
   the NIC is bound to it any more, the operator removes the pool from that
   CiliumNode's `spec.ipam.pools.requested` and `.allocated`, so the new Pod
   can take the address elsewhere. A Pod still bound to an unreachable node
   (Terminating) keeps the claim: as for a StatefulSet, only deleting it
   (`--force`) declares the old process gone.
5. **Release.** When the NIC is removed or the VM deleted, the operator waits
   until no Pod of the NIC exists, then deletes the route, the pool's finalizer
   and the pool. A periodic sweep releases pools whose VM was force-deleted.

The operator needs cluster-wide RBAC for this (pools, CiliumNodes, Nodes,
FRRConfigurations: `contrib/kubernetes/operator/nics/nic-addresses.yaml`). The
ValidatingAdmissionPolicy in the same file confines its writes: pools and
routes only as `qrab-nic-<address>` objects labelled
`app.kubernetes.io/component: vm-nic-address` inside the range, holding or
announcing only that /32 and accepting no routes, routes only in the
policy's `frrNamespace` (`frr-k8s-system`), pools annotated
`ipam.cilium.io/skip-masquerade` exactly as the cluster's masquerade setting
says ([Guest egress](#guest-egress)), and CiliumNode edits only removing
`qrab-nic-*` entries. A site whose `QRAB_FRR_NAMESPACE` is not
`frr-k8s-system` sets `frrNamespace` alike.
`contrib/kubernetes/operator/nics/check-nic-address-policy.sh` checks the
policy against a cluster under both masquerade settings: it installs a
uniquely named copy of the policy, tries each case as a server-side dry run
and deletes the copy.

A moved anchor's first CNI ADD on the new node waits until Cilium has
allocated the pool to that node, which Cilium's `ipam.ciliumNodeUpdateRate`
paces (15 s by default; 1s shortens moves).

### Guest egress

Cilium masquerades pod traffic to anything outside its native routing range
(for example a pod CIDR of `10.244.0.0/16`) as the node's IP. Every
`qrab-nic-<address>` pool states
whether its guest is masqueraded too, through
`ipam.cilium.io/skip-masquerade`: Cilium 1.20.2 gives the endpoints of a
pool annotated exactly `"true"` the no-SNAT flag (eBPF masquerade honours it)
and masquerades a pool annotated `"false"`, or not at all, like any other
pod. Cilium reads it when it allocates the address, so it applies to anchors
created after their pool carries it. Cilium's `only-masquerade-default-pool`
option overrides `"false"`: with it set, no NIC pool is masqueraded.

`QRAB_NIC_MASQUERADE` on the operator chooses:

- **`true`** (the default): pools carry `"false"`. Guests
  reach destinations outside the cluster as the node they run on, so they
  work on clusters whose network routes only node addresses (kind, k3s, most
  cloud networks). Outside the cluster a guest loses its source-address
  identity: its peers see the node's IP, shared with every other masqueraded
  pod on that node. Firewalls beyond the cluster cannot tell a guest from its
  node or from other guests, so they must not grant node addresses anything
  a guest may not have. Inside the cluster guests keep their address, and
  [security groups](#security-groups) still apply: Cilium enforces policy on
  the anchor's identity before it translates the source.
- **`false`**: pools carry `"true"` and guests keep their own /32 on egress,
  as described next. The network beyond the cluster must route the
  NIC range back to the nodes, for example from BGP announcements
  (`QRAB_NIC_ROUTES=frr` or the Cilium BGP control plane) or a static route.

The NIC address admission policy
(`contrib/kubernetes/operator/nics/nic-addresses.yaml`) pins the choice: its
`masquerade` variable must equal the operator's
`QRAB_NIC_MASQUERADE`, and every pool the operator creates must carry exactly
the matching value; an update may keep a pool's annotation as it was or set
the matching value, never another. The NIC component
`contrib/kubernetes/operator/nics` leaves `QRAB_NIC_MASQUERADE` unset, and its
policy says `true`. A mismatch therefore blocks NIC address
claims (the VM reports the refused create) rather than silently changing
egress. The setting lives in that cluster-scoped policy, which only cluster
administrators can change, rather than in a ConfigMap parameter: the policy
confines the operator, and the operator writes ConfigMaps in its own
namespace. When changing the setting, change both
([operator.md](operator.md#guest-nics) shows the patch), then remove and
re-add the NICs whose egress should change: a pool keeps the annotation it
was created with.

#### Without masquerading

Every pool carries `ipam.cilium.io/skip-masquerade: "true"`, so the anchor's
endpoint gets the no-SNAT flag. A guest's connections therefore leave the
cluster from its own /32.
The network beyond the cluster then has to carry the NIC range, for example:

- a gateway or upstream router that learns each /32 from the nodes over BGP
  and forwards the NIC range untranslated. Its firewall is the place to
  decide what guests may reach outside the cluster (for instance public
  destinations but no private ranges) and who outside may reach guests;
- NAT, if any, only at the network edge towards the internet, so hosts on
  the local network see guests by their own addresses.

## Tap datapath

The path is guest virtqueue → vhost-net → tap in the NIC's anchor Pod's
network namespace → Cilium, as for any Pod. Guest frames never enter the VM
Pod. The pieces:

- **The anchor** (operator, [operator.md](operator.md#guest-nics)) is a
  restricted Pod on the VM Pod's node that runs `qrab-manager anchor`. It
  holds the NIC's Cilium endpoint, the /32 from the NIC's pool and the
  security-group labels.
- **qrab-node-agent**, described below, builds the tap in the anchor's network
  namespace and sets the anchor's readiness gate.
- **The manager** asks qrab-node-agent for the queues before each QEMU start.

`qrab-node-agent` (`projects/node-agent`) is a privileged per-node agent with
host PIDs. It runs as a DaemonSet in `qrab-node`
(`contrib/kubernetes/node-agent/base/`) and ships in the operator image with
`ip` and `nft`. A site overlay of that base pins its image, as for the
operator ([operator.md](operator.md#the-node-agent) installs it). Besides
the tap datapath, the agent hands KVM VMs their `/dev/kvm` descriptors
([KVM acceleration](operator.md#kvm-acceleration)). It watches the `qrab`
Pods on its node and plumbs the NIC anchors among them, which the operator
annotates `qrab.dev/nic-datapath: tap`; it leaves other Pods alone.
For each anchor it finds a process of the Pod by its cgroup and enters the
Pod's network namespace. There it:

- creates a persistent multiqueue tap
  (`IFF_TAP|IFF_NO_PI|IFF_MULTI_QUEUE|IFF_VNET_HDR`) named `qt` plus 12 hex
  digits, with a MAC derived from the VM UID and NIC name. Both are the same
  on every node;
- gives the tap `169.254.1.1/32` and `eth0`'s MTU, routes the guest's /32 to
  it, and installs a permanent neighbour entry for the guest's MAC (the
  operator's `nic::mac`);
- enables forwarding, turns off reverse-path filtering, and redirects the
  guest's DNS (`169.254.1.1:53`) to the anchor's own resolver with nftables;
- gives `eth0` the placeholder `169.254.1.2/32` (scope link), then removes the
  /32 from `eth0` last, so Cilium still delivers the address to the anchor and
  the anchor forwards it to the tap. Without an address left on `eth0` the
  kernel flushes the anchor's default route; the agent checks the route
  survived;
- answers DHCP on the tap (see [Data path](#data-path)).

It reports the result as the Pod condition `qrab.dev/nic-plumbed`,
which anchors list as a readiness gate. The
`qrab-node-agent-anchor-status` ValidatingAdmissionPolicy confines that
write to this one condition on NIC anchors of the agent's own node.

A VM's manager connects to `/run/qrab-node-agent/node-agent.sock` and sends
`{"nic":"lan","queues":N}` (`qrab_node_agent::wire::request`; `probe` asks for
the NIC's opaque attachment token instead, and `{"op":"kvm"}` for a
`/dev/kvm` descriptor, see [KVM acceleration](operator.md#kvm-acceleration)).
The operator mounts that
directory into VM Pods read-only through the `qrab-node-agent` claim of a
hostPath PersistentVolume, which Pod Security restricted admits where it
refuses a Pod hostPath. The agent
resolves the peer (`SO_PEERCRED` pid → cgroup → Pod) and refuses anything
but a qrab VM Pod asking for its own NIC on the agent's node. It also
refuses while any process still holds a queue of that tap. Otherwise it
attaches N fresh queues and opens N vhost-net descriptors, then sends both
sets with `SCM_RIGHTS`, ready for `-netdev tap,fds=…,vhost=on,vhostfds=…`.
The agent keeps no tap or vhost-net descriptors. Restarting it re-applies
every plan, which changes nothing, and leaves QEMU's queues alone.
`qrab-node-agent request NIC [N]` runs the client side for diagnosis.

At start it opens `/dev/net/tun` and `/dev/vhost-net`, which also loads
`vhost_net`. If either fails it exits with a message naming the device.
Checks:

- `cargo test -p qrab-node-agent`: unit tests and doctests.
- Its `tests/netns.rs` builds a plan in throwaway namespaces, passes a
  working queue to another namespace and checks the default route survives;
  it also gets a lease from the DHCP responder over a veth.
  It needs root, `ip` and `nft`, and skips without them.
- `contrib/kubernetes/node-agent/check-status-policy.sh` checks the status
  policy against a cluster: it installs a uniquely named copy of the policy
  and a throwaway anchor Pod in `qrab`, tries each case as a server-side dry
  run and deletes both.

## Hot-attach and detach

NICs can be added to or removed from `spec.nics` while the VM runs; the VM
Pod and the guest stay up. The exceptions are a VM's first NIC and its last:
adding the first or removing the last restarts the VM, unless it is a KVM VM
with `spec.cloudInit`. A TCG VM gets its NIC root ports and qrab-node-agent's
socket with its first NIC, and a VM without `spec.cloudInit` gets a
cloud-init seed with it. Setting or clearing `QRAB_NIC_ADDRESS_RANGE`
restarts every KVM VM once, since its root ports come and go with it.

- **PCI layout.** With stable NIC addresses configured, every KVM VM and
  every TCG VM with a NIC boots with four `pcie-root-port` devices
  `nicport0..3` (manager config `nic_slots: 4`), and every NIC sits on its
  own port, since q35's root bus is not hot-pluggable. The manager gives boot
  NICs slots in order. A NIC re-attached after a detach (its anchor was
  replaced, say) takes back its slot while that is free, so it keeps its PCI
  address; a new NIC takes the lowest free slot no detached NIC held.
- **Delivery.** The VM's template hash and the operator's restart decision
  leave out `nics` and the seed's network-config, so a NIC change patches the
  VM ConfigMap instead of replacing the Pod. The kubelet refreshes `vm.json`
  in the running Pod (up to about a minute), and the manager re-reads it each
  heartbeat.
- **Attach.** The operator claims the new NIC's address and creates its
  anchor as usual. The manager asks qrab-node-agent for the tap and vhost-net
  queues, hands them to QEMU with QMP `getfd` (SCM_RIGHTS on the QMP socket,
  qrab-qapi's
  [protocol.md](https://github.com/qrab-dev/qrab-qapi/blob/main/docs/protocol.md)),
  then `netdev_add tap,fds=…,vhost=on` and
  `device_add virtio-net-pci,bus=nicport<slot>`. Refusals (the anchor still
  plumbing) back off 1 s, 2 s, 4 s … up to 60 s. Each call to qrab-node-agent
  waits at most 2 s, so a slow agent cannot stall the manager's heartbeat.
- **Detach.** `device_del`, then, once the guest has released the device (it
  is gone from `/machine/peripheral`; asked again after 30 s), `netdev_del`.
  The operator deletes the anchor and releases the address.
- **Guests.** A hot-added NIC is configured by qrab-node-agent's DHCP (the seed
  lists it from the next start); the guest must run DHCP on new interfaces.
- **Power cycles.** An in-pod power cycle boots with the ConfigMap's current
  NICs and seed.

One run added a NIC to a running CirrOS VM with 1 vCPU, removed it and
replaced the first NIC's anchor; the VM Pod and boot id stayed the same:

| Step | Result |
|---|---|
| Add a second NIC | reachable from the guest after 70 s, same Pod and boot |
| Remove it | unplugged after 82 s, anchor and pool released |
| Delete the first NIC's anchor | the guest reaches the host through it again after 31 s |

Nearly all of the add and remove time is the kubelet refreshing the ConfigMap;
the QMP steps take milliseconds. Re-attach is the anchor's recreation and
plumbing plus up to one 5 s probe interval.

In one run, five add and remove cycles on one VM took 70–88 s to attach and
60–74 s to detach. The NIC got the same address and `eth1` each time, the
manager attached it exactly five times with no refused try, the VM Pod and
boot id never changed, and the anchor replacement (34 s) passed afterwards.

## Security

What is tested, and how:

- **Inputs of qrab-node-agent** (`cargo test -p qrab-node-agent`): seeded
  fuzz tests send 50,000 random and mutated DHCP packets (none panics, none
  is answered for a foreign MAC, every answer carries the lease) and 20,000
  random wire requests. A whole request must arrive within 5 s; NIC names
  are DNS labels; `queues` is bounded before any descriptor is opened. At
  most 16 control connections are served at once.
- **Who gets descriptors** (unit tests): qrab-node-agent authenticates the
  peer by `SO_PEERCRED` → host-view cgroup v2 → API-owned Pod, and hands a VM
  Pod only its own NICs. The cgroup record must be one `0::` entry with an
  exact Pod component under kubelet's standard `/kubepods.slice`
  (systemd/QoS slices) or `/kubepods` (cgroupfs/QoS) root.
  A Pod UID embedded in a user scope or delegated subtree grants nothing;
  extra records, malformed components, namespace-relative paths, custom roots
  and cgroup v1 fail closed. The same check selects anchor namespace
  processes, so a host lookalike cannot become an anchor. The privileged
  `hostPID` qrab-node-agent DaemonSet must retain the host's unified cgroup
  view. A NIC the VM lacks is refused, and a tap QEMU already holds is
  refused too.
  Anchor discovery also matches the declared `anchor` container's observed
  Running status and complete 64-hex runtime ID to the direct container cgroup
  scope. An older live same-UID process is insufficient. Containerd, CRI-O and
  Docker-style IDs/scopes are supported; unknown, missing or terminated
  container identity waits for a usable current observation. Ready is not
  required: the anchor executable only waits for termination, so it can start
  before qrab-node-agent sets the readiness gate. A process restart in the
  same namespace preserves the attachment token and reusable DHCP socket.
  The original Unix peer is pinned with `SO_PEERPIDFD` and checked through
  admission, so a numeric PID reused after peer exit cannot name another Pod.
  This requires Linux 6.5+ with `SO_PEERPIDFD`; qrab-node-agent probes it at
  startup and refuses unsupported kernels instead of falling back to numeric
  identity. Proc directories are opened before membership checks, and
  namespace and resolver reads use those held directory descriptors.
  Namespace entry and DHCP socket setup use an already-open namespace file,
  without later reopening `/proc/<pid>` after authorization. Default tests
  replace private fake-proc directories to check the binding. The explicit
  peer-exit fixture uses only a private Unix socket/child on a supported
  kernel:

  ```sh
  cargo test --locked -p qrab-node-agent original_socket_peer_exit_cannot_become_a_replacement_process -- --ignored --nocapture
  ```

  These local tests do not grant live VM descriptors or mutate live namespaces.
- **What a guest can reach** (one run against a cluster): a guest in a group
  admitting only world egress reached the world but not the node's kubelet
  (10250) or SSH, cluster DNS, another VM's NIC, or the anchor's own
  addresses.
  With the group widened to the whole cluster, the node's kubelet answered,
  as it would any Pod, so groups should not admit `cluster` or `host`
  without need.
- **Spoofing**: a datagram the guest sent from a forged source address never
  arrived (Cilium drops traffic whose source is not the endpoint's address),
  while its genuine datagram did.

## Stability

A soak run pinged a fresh VM every 0.2 s while its guest streamed over one
TCP connection, and restarted qrab-node-agent, then the Cilium agent, on the
VM's node.

Results from a three-node cluster:

- qrab-node-agent restart on the VM's node: longest ping gap 0.21 s, stream gap
  1.00 s (its send interval), stream intact. The guest holds its tap and
  vhost-net descriptors through QEMU; the agent re-plumbs nothing that
  works.
- Cilium agent restart on the VM's node: longest ping gap 0.21 s, stream gap
  1.00 s, stream intact.

## Limits

- Guest NICs need Cilium ([Cilium requirements](#cilium-requirements)),
  stable NIC addresses and qrab-node-agent on the VM Pod's node. Calico is
  not supported yet.
- Adding a VM's first NIC, or removing its last, restarts the VM unless it
  is a KVM VM with `spec.cloudInit` ([Hot-attach](#hot-attach-and-detach)).
- Each NIC has one IPv4 address, a /32 from `QRAB_NIC_ADDRESS_RANGE`.
- At most 4 NICs per VM.
- A NIC change takes effect when the kubelet refreshes the VM ConfigMap,
  about a minute; a hot-added NIC needs the guest to run DHCP on it.

## Guest traffic encryption

qrab does not encrypt guest NIC traffic: guests keep their own protocols.
To encrypt guest traffic between nodes, enable the CNI's transparent
encryption (Cilium WireGuard or IPsec); it covers node-to-node links only.
