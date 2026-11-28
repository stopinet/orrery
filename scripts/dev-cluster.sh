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
# Usage: scripts/dev-cluster.sh [up|down|workloads|fake-metrics|demo-kubeconfig]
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
  if kind get clusters 2>/dev/null | grep -Fx "$name" >/dev/null; then
    echo "cluster $name exists"
  else
    echo "$KIND_CONFIG" | kind create cluster --name "$name" --image "$NODE_IMAGE" --config - --wait 120s
  fi
}

# Sample workloads use a busybox image that kind preloads on every node, so they
# work without pulling from Docker Hub (rate limits) or behind restrictive proxies.
sample_image() {
  # Rows without a tag (`<none>`) would give an invalid reference; callers fall
  # back to busybox when nothing matches or crictl is unavailable.
  docker exec "$1-control-plane" crictl images 2>/dev/null \
    | awk '/local-path-helper/ && $2 != "<none>" && !found {print $1":"$2; found=1}' \
    || true
  # awk reads to the end: exiting early would kill crictl with SIGPIPE, which
  # pipefail turns into a script failure (exit code 141).
}

apply_manifest() {
  local ctx=$1 file=$2 node=${1#kind-}
  local img
  img=$(sample_image "$node") || true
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
  # Storage, RBAC, policies, Helm release Secrets and sample custom resources
  # (dev only). Applied twice: the custom resources need their CRDs established.
  apply_manifest kind-orrery-dev "$HERE/manifests/extras.yaml" >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev wait --for=condition=Established --timeout=60s \
    crd/certificates.cert-manager.io crd/issuers.cert-manager.io \
    crd/gitrepositories.source.toolkit.fluxcd.io >/dev/null
  apply_manifest kind-orrery-dev "$HERE/manifests/extras.yaml"
  # Flux-like objects: mark one HelmRelease as failed through the status subresource.
  sleep 2
  kubectl --context kind-orrery-dev -n data patch helmrelease ledger-db --subresource=status --type=merge -p \
    '{"status":{"conditions":[{"type":"Ready","status":"False","reason":"InstallFailed","message":"Helm install failed: timed out waiting for the condition","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n data patch helmrelease redis --subresource=status --type=merge -p \
    '{"status":{"conditions":[{"type":"Ready","status":"True","reason":"InstallSucceeded","message":"Release reconciliation succeeded","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n payments patch certificate pay-orrery-local --subresource=status --type=merge -p \
    '{"status":{"notAfter":"2027-03-01T00:00:00Z","conditions":[{"type":"Ready","status":"True","reason":"Ready","message":"Certificate is up to date and has not expired","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n payments patch certificate api-orrery-local --subresource=status --type=merge -p \
    '{"status":{"conditions":[{"type":"Ready","status":"False","reason":"Pending","message":"Issuing certificate as Secret does not exist","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n flux-system patch gitrepository fleet --subresource=status --type=merge -p \
    '{"status":{"artifact":{"revision":"main@sha1:4f9c2e1d7b"},"conditions":[{"type":"Ready","status":"True","reason":"Succeeded","message":"stored artifact for revision main@sha1:4f9c2e1d7b","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n flux-system patch kustomization apps --subresource=status --type=merge -p \
    '{"status":{"lastAppliedRevision":"main@sha1:4f9c2e1d7b","lastAttemptedRevision":"main@sha1:9a03b5c6e2","inventory":{"entries":[{"id":"payments_web_apps_Deployment","v":"v1"},{"id":"payments_web__Service","v":"v1"},{"id":"payments_web_networking.k8s.io_Ingress","v":"v1"},{"id":"payments_payment-api_apps_Deployment","v":"v1"},{"id":"payments_payment-api-config__ConfigMap","v":"v1"},{"id":"payments_payment-api-legacy__ConfigMap","v":"v1"},{"id":"payments_web_policy_PodDisruptionBudget","v":"v1"},{"id":"_orrery-viewer_rbac.authorization.k8s.io_ClusterRole","v":"v1"},{"id":"payments_web_monitoring.coreos.com_ServiceMonitor","v":"v1"},{"id":"payments_web-alerts_monitoring.coreos.com_PrometheusRule","v":"v1"}]},"conditions":[{"type":"Ready","status":"False","reason":"BuildFailed","message":"kustomize build failed: accumulating resources: apps/dev/payment-api: no such file","lastTransitionTime":"2026-01-01T00:00:00Z"},{"type":"Healthy","status":"True","reason":"Succeeded","message":"Health check passed","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  # The bitnami HelmRepository is a kind this cluster does not serve: it must show
  # as not watched rather than loading forever.
  kubectl --context kind-orrery-dev -n flux-system patch kustomization flux-system --subresource=status --type=merge -p \
    '{"status":{"lastAppliedRevision":"main@sha1:4f9c2e1d7b","inventory":{"entries":[{"id":"flux-system_flux-system_kustomize.toolkit.fluxcd.io_Kustomization","v":"v1"},{"id":"flux-system_apps_kustomize.toolkit.fluxcd.io_Kustomization","v":"v1"},{"id":"flux-system_fleet_source.toolkit.fluxcd.io_GitRepository","v":"v1"},{"id":"data_redis_helm.toolkit.fluxcd.io_HelmRelease","v":"v2"},{"id":"data_ledger-db_helm.toolkit.fluxcd.io_HelmRelease","v":"v2"},{"id":"flux-system_bitnami_source.toolkit.fluxcd.io_HelmRepository","v":"v1"},{"id":"_flux-system__Namespace","v":"v1"}]},"conditions":[{"type":"Ready","status":"True","reason":"ReconciliationSucceeded","message":"Applied revision: main@sha1:4f9c2e1d7b","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n payments label deployment web --overwrite \
    kustomize.toolkit.fluxcd.io/name=apps kustomize.toolkit.fluxcd.io/namespace=flux-system >/dev/null 2>&1 || true
  # The redis HelmRelease's graph finds what it installed by helm-controller's labels.
  kubectl --context kind-orrery-dev -n payments label deployment cache --overwrite \
    helm.toolkit.fluxcd.io/name=redis helm.toolkit.fluxcd.io/namespace=data >/dev/null 2>&1 || true
  kubectl --context kind-orrery-dev -n payments patch issuer letsencrypt --subresource=status --type=merge -p \
    '{"status":{"conditions":[{"type":"Ready","status":"True","reason":"ACMEAccountRegistered","message":"The ACME account was registered","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}' \
    >/dev/null 2>&1 || true
}

# Dev-only: serve metrics.k8s.io from the host when metrics-server's image cannot
# be pulled (e.g. registry.k8s.io blocked). See scripts/fake-metrics.py.
fake_metrics() {
  local dir="$HERE/.fake-metrics" port=4443 gw
  mkdir -p "$dir"
  if [ ! -f "$dir/cert.pem" ]; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 365 -subj "/CN=fake-metrics" \
      -keyout "$dir/key.pem" -out "$dir/cert.pem" >/dev/null 2>&1
  fi
  gw=$(docker network inspect kind -f '{{range .IPAM.Config}}{{.Gateway}} {{end}}' | awk '{print $1}')
  for c in "${CLUSTERS[@]}"; do
    local ctx="kind-$c"
    pkill -f "fake-metrics.py $ctx " 2>/dev/null || true
    nohup python3 "$HERE/fake-metrics.py" "$ctx" "$port" "$dir/cert.pem" "$dir/key.pem" \
      >"$dir/$c.log" 2>&1 &
    # The aggregator must reach the host directly; kind copies the host's proxy
    # settings into the API server, which would route this call through the proxy.
    if docker exec "$c-control-plane" grep -qE -- '- name: (HTTPS?_PROXY|https?_proxy)$' \
        /etc/kubernetes/manifests/kube-apiserver.yaml; then
      docker exec "$c-control-plane" sed -i -E \
        '/- name: (https?_proxy|HTTPS?_PROXY|no_proxy|NO_PROXY)$/{N;d}' \
        /etc/kubernetes/manifests/kube-apiserver.yaml
      docker exec "$c-control-plane" systemctl restart kubelet
      sleep 5
      until kubectl --context "$ctx" get --raw /readyz >/dev/null 2>&1; do sleep 2; done
    fi
    kubectl --context "$ctx" -n kube-system delete deployment metrics-server --ignore-not-found >/dev/null
    kubectl --context "$ctx" apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Service
metadata: {name: metrics-server, namespace: kube-system}
spec:
  ports: [{name: https, port: 443, targetPort: $port}]
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata:
  name: metrics-server-fake
  namespace: kube-system
  labels: {kubernetes.io/service-name: metrics-server}
addressType: IPv4
ports: [{name: https, port: $port, protocol: TCP}]
endpoints: [{addresses: ["$gw"]}]
---
apiVersion: apiregistration.k8s.io/v1
kind: APIService
metadata: {name: v1beta1.metrics.k8s.io}
spec:
  group: metrics.k8s.io
  version: v1beta1
  groupPriorityMinimum: 100
  versionPriority: 100
  insecureSkipTLSVerify: true
  service: {name: metrics-server, namespace: kube-system, port: 443}
YAML
    kubectl --context "$ctx" -n kube-system patch service metrics-server --type=json \
      -p '[{"op":"remove","path":"/spec/selector"}]' >/dev/null 2>&1 || true
    port=$((port + 1))
  done
  echo "fake metrics API running (logs in $dir)"
}

# Writes a second kubeconfig with two broken contexts (one offline, one with
# rejected credentials) to show Orrery's Offline and Auth expired states:
#   KUBECONFIG=~/.kube/config:scripts/.demo-kubeconfig.yaml orrery
demo_kubeconfig() {
  local server
  server=$(kubectl config view -o jsonpath='{.clusters[?(@.name=="kind-orrery-dev")].cluster.server}')
  cat >"$HERE/.demo-kubeconfig.yaml" <<YAML
apiVersion: v1
kind: Config
clusters:
- name: onprem-vienna
  cluster: {server: "https://10.255.255.1:6443", insecure-skip-tls-verify: true}
- name: staging-expired
  cluster: {server: "$server", insecure-skip-tls-verify: true}
contexts:
- name: onprem-vienna
  context: {cluster: onprem-vienna, user: vienna}
- name: staging-eu-expired
  context: {cluster: staging-expired, user: expired}
users:
- name: vienna
  user: {token: offline}
- name: expired
  user: {token: this-token-has-expired}
YAML
  echo "wrote $HERE/.demo-kubeconfig.yaml"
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
  fake-metrics) fake_metrics ;;
  demo-kubeconfig) demo_kubeconfig ;;
  *) echo "usage: $0 [up|down|workloads|fake-metrics|demo-kubeconfig]" >&2; exit 2 ;;
esac
