#!/usr/bin/env bash
# Creates two local kind clusters with sample workloads for developing and testing
# Orrery:
#
#   kind-orrery-dev    sample apps, a crash-looping pod, a pod near its memory limit,
#                      an OOM-killed pod, a pending pod, jobs, Flux-style HelmReleases
#   kind-orrery-prod   a smaller "production" cluster (gets the Production badge)
#
# Both get metrics-server so CPU/memory bars work.
#
# Usage: scripts/dev-cluster.sh [up|down|workloads]
set -euo pipefail

CLUSTERS=(orrery-dev orrery-prod)
# v1.34 still runs on cgroup v1 hosts (1.35+ kubelets refuse cgroup v1 by default).
NODE_IMAGE=${KIND_NODE_IMAGE:-kindest/node:v1.34.11}
METRICS_SERVER_VERSION=${METRICS_SERVER_VERSION:-v0.8.0}
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

need() { command -v "$1" >/dev/null || { echo "missing: $1" >&2; exit 1; }; }
need kind
need kubectl
need docker

# restrict_oom_score_adj lets kind run on hosts that forbid lowering oom_score_adj
# (some sandboxes and rootless setups); it is harmless elsewhere.
KIND_CONFIG='kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
containerdConfigPatches:
- |-
  [plugins."io.containerd.cri.v1.runtime"]
    restrict_oom_score_adj = true'

create() {
  local name=$1
  if kind get clusters 2>/dev/null | grep -qx "$name"; then
    echo "cluster $name exists"
  else
    echo "$KIND_CONFIG" | kind create cluster --name "$name" --image "$NODE_IMAGE" --config - --wait 120s
  fi
}

# Sample workloads use a busybox image that kind preloads on every node, so they
# work without pulling from Docker Hub (rate limits) or behind restrictive proxies.
sample_image() {
  docker exec "$1-control-plane" crictl images 2>/dev/null \
    | awk '/local-path-helper/ {print $1":"$2; exit}'
}

apply_manifest() {
  local ctx=$1 file=$2 node=${1#kind-}
  local img
  img=$(sample_image "$node")
  img=${img:-busybox:1.37}
  sed "s|busybox:1.37|$img|g" "$file" | kubectl --context "$ctx" apply -f -
}

metrics_server() {
  local ctx=$1
  kubectl --context "$ctx" apply -f \
    "https://github.com/kubernetes-sigs/metrics-server/releases/download/${METRICS_SERVER_VERSION}/components.yaml" >/dev/null \
    || { echo "warning: could not install metrics-server in $ctx (CPU/memory bars will show –)"; return 0; }
  # kind's kubelets use self-signed certificates.
  kubectl --context "$ctx" -n kube-system patch deployment metrics-server --type=json \
    -p '[{"op":"add","path":"/spec/template/spec/containers/0/args/-","value":"--kubelet-insecure-tls"}]' \
    >/dev/null 2>&1 || true
}

workloads() {
  # The manifest creates Flux CRDs and objects of those kinds: apply twice so the
  # objects go in once the CRDs are established.
  apply_manifest kind-orrery-dev "$HERE/manifests/dev.yaml" >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev wait --for=condition=Established --timeout=60s \
    crd/helmreleases.helm.toolkit.fluxcd.io crd/kustomizations.kustomize.toolkit.fluxcd.io >/dev/null
  apply_manifest kind-orrery-dev "$HERE/manifests/dev.yaml"
  apply_manifest kind-orrery-prod "$HERE/manifests/prod.yaml"
  # Flux-like objects: mark one HelmRelease as failed through the status subresource.
  sleep 2
  kubectl --context kind-orrery-dev -n data patch helmrelease ledger-db --subresource=status --type=merge -p \
    '{"status":{"conditions":[{"type":"Ready","status":"False","reason":"InstallFailed","message":"Helm install failed: timed out waiting for the condition","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n data patch helmrelease redis --subresource=status --type=merge -p \
    '{"status":{"conditions":[{"type":"Ready","status":"True","reason":"InstallSucceeded","message":"Release reconciliation succeeded","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
}

up() {
  for c in "${CLUSTERS[@]}"; do create "$c"; done
  for c in "${CLUSTERS[@]}"; do metrics_server "kind-$c"; done
  workloads
  echo
  echo "Contexts: kind-orrery-dev, kind-orrery-prod (in ${KUBECONFIG:-$HOME/.kube/config})"
}

down() {
  for c in "${CLUSTERS[@]}"; do kind delete cluster --name "$c" || true; done
}

case "${1:-up}" in
  up) up ;;
  down) down ;;
  workloads) workloads ;;
  *) echo "usage: $0 [up|down|workloads]" >&2; exit 2 ;;
esac
