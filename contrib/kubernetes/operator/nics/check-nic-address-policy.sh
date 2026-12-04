#!/usr/bin/env bash
# Live check of nic-addresses.yaml's admission policy. It installs a uniquely
# named copy of the policy, bound to a throwaway identity (impersonated with
# system:masters so RBAC never decides), and deletes it on exit; every write it
# checks is a server-side dry run, so the production policy, the operator and
# the cluster's pools and nodes are untouched. The copy is checked with its
# masquerade variable false (pools keep skip-masquerade "true"), then true
# (pools carry "false"), whatever the file and the cluster use. Needs an admin
# context that may impersonate, and Cilium's CiliumNode and CiliumPodIPPool
# APIs; the route checks also need frr-k8s and a node FRRConfiguration in
# frr-k8s-system.
#
#   bash contrib/kubernetes/operator/nics/check-nic-address-policy.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
suffix=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
policy=qrab-operator-nic-addresses-check-$suffix
who=system:serviceaccount:qrab-nic-check-$suffix:qrab-operator
as=(--as="$who" --as-group=system:masters --as-group=system:authenticated)
cleanup() {
  kubectl delete validatingadmissionpolicybinding "$policy" --ignore-not-found >/dev/null
  kubectl delete validatingadmissionpolicy "$policy" --ignore-not-found >/dev/null
}
trap cleanup EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
expect_denied() {
  local what=$1 output; shift
  if output=$("$@" 2>&1); then fail "$what was allowed"; fi
  case $output in
    *"$policy"*) echo "ok: $what denied" ;;
    *) fail "$what was refused for another reason: $output" ;;
  esac
}
expect_allowed() {
  local what=$1 output; shift
  output=$("$@" 2>&1) || fail "$what was refused: $output"
  echo "ok: $what allowed"
}

install() { # masquerade (true|false): apply the policy copy with that setting
  python3 - "$here/nic-addresses.yaml" "$policy" "$who" "$1" <<'EOF' | kubectl apply -f - >/dev/null
import re, sys
text, policy, who, masquerade = open(sys.argv[1]).read(), *sys.argv[2:]
assert masquerade in ('true', 'false')
docs = [d for d in text.split('\n---\n') if 'kind: ValidatingAdmissionPolicy' in d]
out = '\n---\n'.join(docs)
out = out.replace('name: qrab-operator-nic-addresses\n', f'name: {policy}\n')
out = out.replace('policyName: qrab-operator-nic-addresses\n', f'policyName: {policy}\n')
assert out.count("'system:serviceaccount:qrab:qrab-operator'") == 1
out = out.replace("'system:serviceaccount:qrab:qrab-operator'", f"'{who}'")
out, n = re.subn(r'(- name: masquerade\n    expression: )"(?:true|false)"', rf'\g<1>"{masquerade}"', out)
assert n == 1
print(out)
EOF
}

pool() { # name cidr [component] [skip-masquerade value, or "none" for no annotation]
  local annotations="annotations: {ipam.cilium.io/skip-masquerade: '${4-true}'}"
  [ "${4-}" = none ] && annotations="annotations: {}"
  cat <<EOF
apiVersion: cilium.io/v2alpha1
kind: CiliumPodIPPool
metadata:
  name: $1
  labels: {app.kubernetes.io/name: qrab, app.kubernetes.io/component: ${3:-vm-nic-address}}
  $annotations
  finalizers: [qrab.dev/nic-address]
spec: {ipv4: {cidrs: ['$2'], maskSize: 32}}
EOF
}
route() { # namespace name prefix [extra neighbor yaml]
  cat <<EOF
apiVersion: frrk8s.metallb.io/v1beta1
kind: FRRConfiguration
metadata:
  name: $2
  namespace: $1
  labels: {app.kubernetes.io/name: qrab, app.kubernetes.io/component: vm-nic-address}
spec:
  nodeSelector: {matchLabels: {kubernetes.io/hostname: node-a}}
  bgp:
    routers:
    - asn: 64512
      prefixes: ['$3']
      neighbors:
      - address: 192.0.2.1
        asn: 64513
        toAdvertise: {allowed: {mode: filtered, prefixes: ['$3']}}
        ${4:-}
EOF
}
create() { kubectl create --dry-run=server "${as[@]}" -o name -f -; }
export -f pool route create
export policy who
run() { bash -c "as=(${as[*]}); $1"; }

# Policies take effect asynchronously on each API server; wait until a write
# the installed copy refuses (and the one before it allowed) is refused five
# times in a row.
settle() { # pipeline for run
  local refused=0
  for _ in $(seq 1 90); do
    if run "$1" >/dev/null 2>&1; then
      refused=0
    else
      refused=$((refused + 1)); [ "$refused" -ge 5 ] && return
    fi
    sleep 1
  done
}
# Pool moves: a NIC pool added to a CiliumNode.
pool_moves=expect_denied
# The first labelled NIC pool of the cluster, if any, for update checks.
live=$(kubectl get ciliumpodippools -l app.kubernetes.io/component=vm-nic-address -o jsonpath='{.items[*].metadata.name}')
live=${live%% *}
live_pool() { # masquerade: update checks against the live pool
  [ -n "$live" ] || { echo "skip: no live NIC pool to update"; return; }
  local value skip=true; [ "$1" = true ] && skip=false
  value=$(kubectl get ciliumpodippool "$live" -o jsonpath='{.metadata.annotations.ipam\.cilium\.io/skip-masquerade}')
  local flipped=true; [ "$value" = true ] && flipped=false
  expect_allowed "an update keeping a live pool's skip-masquerade ($1)" kubectl patch ciliumpodippool "$live" --type merge --dry-run=server "${as[@]}" -p '{"metadata":{"labels":{"app.kubernetes.io/component":"vm-nic-address"}}}'
  if [ "$value" = "$skip" ]; then
    expect_denied "flipping a live pool's skip-masquerade ($1)" kubectl patch ciliumpodippool "$live" --type merge --dry-run=server "${as[@]}" -p "{\"metadata\":{\"annotations\":{\"ipam.cilium.io/skip-masquerade\":\"$flipped\"}}}"
  else
    expect_allowed "setting a live pool's skip-masquerade to the configured \"$skip\" ($1)" kubectl patch ciliumpodippool "$live" --type merge --dry-run=server "${as[@]}" -p "{\"metadata\":{\"annotations\":{\"ipam.cilium.io/skip-masquerade\":\"$skip\"}}}"
  fi
  expect_denied "dropping a live pool's skip-masquerade ($1)" kubectl patch ciliumpodippool "$live" --type merge --dry-run=server "${as[@]}" -p '{"metadata":{"annotations":{"ipam.cilium.io/skip-masquerade":null}}}'
}

# Masquerade false (QRAB_NIC_MASQUERADE=false): guests keep their own
# address, so every pool carries skip-masquerade "true".
install false
settle "pool qrab-nic-10-244-3-5 10.244.3.5/32 | create"
expect_allowed "a labelled /32 pool in the range" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 | create"
expect_denied "a pool outside the NIC range" run "pool qrab-nic-10-244-3-5 10.244.3.5/32 | create"
expect_denied "a pool whose CIDR is not its name" run "pool qrab-nic-10-244-128-250 10.244.128.251/32 | create"
expect_denied "a wider pool" run "pool qrab-nic-10-244-128-0 10.244.128.0/24 | create"
expect_denied "an unlabelled pool" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 other | create"
expect_denied "a pool that masquerades its guest" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 vm-nic-address false | create"
expect_denied "a pool with an empty skip-masquerade" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 vm-nic-address '' | create"
expect_denied "a pool without skip-masquerade" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 vm-nic-address none | create"
live_pool false
expect_denied "resizing the default pool" kubectl patch ciliumpodippool default --type merge --dry-run=server "${as[@]}" -p '{"spec":{"ipv4":{"cidrs":["10.244.0.0/16"]}}}'
expect_denied "deleting the default pool" kubectl delete ciliumpodippool default --dry-run=server "${as[@]}"
# NIC routes (QRAB_NIC_ROUTES=frr), where frr-k8s serves FRRConfigurations.
if kubectl api-resources --api-group=frrk8s.metallb.io -o name | grep -qx 'frrconfigurations.frrk8s.metallb.io'; then
  expect_allowed "a NIC route in frr-k8s-system" run "route frr-k8s-system qrab-nic-10-244-128-250 10.244.128.250/32 | create"
  expect_denied "a NIC route elsewhere" run "route default qrab-nic-10-244-128-250 10.244.128.250/32 | create"
  expect_denied "a route announcing another prefix" run "route frr-k8s-system qrab-nic-10-244-128-250 10.244.0.0/24 | create"
  expect_denied "a route that accepts routes" run "route frr-k8s-system qrab-nic-10-244-128-250 10.244.128.250/32 'toReceive: {allowed: {mode: all}}' | create"
  # A node's own route: an FRRConfiguration that is not a NIC route.
  base_route=$(kubectl -n frr-k8s-system get frrconfiguration -l 'app.kubernetes.io/component!=vm-nic-address' -o jsonpath='{.items[*].metadata.name}')
  base_route=${base_route%% *}
  [[ -n $base_route ]] || fail "no node FRRConfiguration in frr-k8s-system"
  expect_denied "changing a node's base route" kubectl -n frr-k8s-system patch frrconfiguration "$base_route" --type merge --dry-run=server "${as[@]}" -p '{"metadata":{"labels":{"x":"y"}}}'
else
  echo "skip: no FRRConfiguration API (frr-k8s), so no NIC route checks"
fi
node=$(kubectl get ciliumnodes -o jsonpath='{.items[*].metadata.name}')
node=${node%% *}
[[ -n $node ]] || fail "no CiliumNode"
allocated=$(kubectl get ciliumnode "$node" -o jsonpath='{.spec.ipam.pools.allocated}')
expect_denied "dropping a node's default pool" kubectl patch ciliumnode "$node" --type merge --dry-run=server "${as[@]}" -p '{"spec":{"ipam":{"pools":{"allocated":[]}}}}'
expect_denied "relabelling a CiliumNode" kubectl patch ciliumnode "$node" --type merge --dry-run=server "${as[@]}" -p '{"metadata":{"labels":{"x":"y"}}}'
expect_allowed "rewriting a node's pools unchanged" kubectl patch ciliumnode "$node" --type merge --dry-run=server "${as[@]}" -p "{\"spec\":{\"ipam\":{\"pools\":{\"allocated\":$allocated}}}}"
requested=$(kubectl get ciliumnode "$node" -o jsonpath='{.spec.ipam.pools.requested}')
grow() { # key entry: the node's list with entry appended
  local current; [ "$1" = requested ] && current=$requested || current=$allocated
  python3 -c 'import json,sys; print(json.dumps(json.loads(sys.argv[1] or "[]") + [json.loads(sys.argv[2])]))' "$current" "$2"
}
move() { # requested-entry allocated-entry
  kubectl patch ciliumnode "$node" --type merge --dry-run=server "${as[@]}" \
    -p "{\"spec\":{\"ipam\":{\"pools\":{\"requested\":$(grow requested "$1"),\"allocated\":$(grow allocated "$2")}}}}"
}
want='{"pool":"qrab-nic-10-244-128-250","needed":{"ipv4-addrs":1}}'
have='{"pool":"qrab-nic-10-244-128-250","cidrs":["10.244.128.250/32"]}'
"$pool_moves" "moving a NIC pool to a node" move "$want" "$have"
expect_denied "moving a pool outside the range" move '{"pool":"qrab-nic-10-244-3-5","needed":{"ipv4-addrs":1}}' '{"pool":"qrab-nic-10-244-3-5","cidrs":["10.244.3.5/32"]}'
expect_denied "allocating a CIDR its pool name does not give" move "$want" '{"pool":"qrab-nic-10-244-128-250","cidrs":["10.244.128.0/24"]}'
expect_denied "requesting more than one NIC address" move '{"pool":"qrab-nic-10-244-128-250","needed":{"ipv4-addrs":2}}' "$have"
expect_denied "adding a non-NIC pool" move '{"pool":"default","needed":{"ipv4-addrs":1}}' '{"pool":"default","cidrs":["10.244.128.250/32"]}'

# Masquerade true (QRAB_NIC_MASQUERADE=true, the default): pools say
# skip-masquerade "false"; everything else stays as strict.
install true
settle "pool qrab-nic-10-244-128-250 10.244.128.250/32 | create"
expect_allowed "a labelled /32 pool that masquerades its guest" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 vm-nic-address false | create"
expect_denied "a pool keeping its guest's address in a masquerading cluster" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 vm-nic-address true | create"
expect_denied "a masquerading pool without skip-masquerade" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 vm-nic-address none | create"
expect_denied "a masquerading pool outside the NIC range" run "pool qrab-nic-10-244-3-5 10.244.3.5/32 vm-nic-address false | create"
expect_denied "a masquerading pool whose CIDR is not its name" run "pool qrab-nic-10-244-128-250 10.244.128.251/32 vm-nic-address false | create"
expect_denied "a wider masquerading pool" run "pool qrab-nic-10-244-128-0 10.244.128.0/24 vm-nic-address false | create"
expect_denied "an unlabelled masquerading pool" run "pool qrab-nic-10-244-128-250 10.244.128.250/32 other false | create"
expect_denied "a masquerading pool not named for its address" run "pool masq-10-244-128-250 10.244.128.250/32 vm-nic-address false | create"
live_pool true
expect_denied "resizing the default pool (masquerading)" kubectl patch ciliumpodippool default --type merge --dry-run=server "${as[@]}" -p '{"spec":{"ipv4":{"cidrs":["10.244.0.0/16"]}}}'
expect_denied "unmasking the default pool" kubectl patch ciliumpodippool default --type merge --dry-run=server "${as[@]}" -p '{"metadata":{"annotations":{"ipam.cilium.io/skip-masquerade":"false"}}}'
echo "PASS: NIC address policy"
