#!/usr/bin/env python3
"""Dev-only stand-in for metrics-server.

Some sandboxes cannot pull metrics-server's image (registry.k8s.io). This script
serves the metrics.k8s.io/v1beta1 API over HTTPS from the host and is registered
in a kind cluster as the backend of the `v1beta1.metrics.k8s.io` APIService (see
`scripts/dev-cluster.sh fake-metrics`). Usage numbers are derived from the real
pods' requests/limits with deterministic variation, plus a few hand-picked cases
(a pod near its memory limit, pods above their memory request).

Usage: fake-metrics.py <kube-context> <port> <cert.pem> <key.pem> [bind-host]
"""
import hashlib
import json
import ssl
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CONTEXT, PORT, CERT, KEY = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
BIND = sys.argv[5] if len(sys.argv) > 5 else "127.0.0.1"
GV = "metrics.k8s.io/v1beta1"

_cache = {"t": 0.0, "pods": [], "nodes": []}
_lock = threading.Lock()


def kubectl_json(*args):
    out = subprocess.run(
        ["kubectl", "--context", CONTEXT, *args, "-o", "json"],
        capture_output=True, text=True, timeout=20, check=False,
    )
    return json.loads(out.stdout or '{"items": []}')["items"]


def refresh():
    with _lock:
        if time.time() - _cache["t"] < 10:
            return _cache["pods"], _cache["nodes"]
    pods = kubectl_json("get", "pods", "-A")
    nodes = kubectl_json("get", "nodes")
    with _lock:
        _cache.update(t=time.time(), pods=pods, nodes=nodes)
    return pods, nodes


def jitter(name, lo, hi):
    """Deterministic value in [lo, hi) that drifts slowly over time."""
    slot = int(time.time() // 30)
    h = int(hashlib.sha1(f"{name}:{slot}".encode()).hexdigest()[:8], 16)
    return lo + (h % 1000) / 1000.0 * (hi - lo)


def parse_q(q, cpu):
    if q is None:
        return None
    units = {"Ki": 2**10, "Mi": 2**20, "Gi": 2**30, "m": 1e-3, "k": 1e3, "M": 1e6, "G": 1e9}
    for suffix, mult in units.items():
        if q.endswith(suffix):
            v = float(q[: -len(suffix)]) * mult
            break
    else:
        v = float(q)
    return v * 1000 if cpu else v


def container_usage(pod, c):
    name = pod["metadata"]["name"]
    res = c.get("resources", {})
    req = res.get("requests", {})
    lim = res.get("limits", {})
    cpu_req = parse_q(req.get("cpu"), True) or 10
    mem_req = parse_q(req.get("memory"), False) or 24 * 2**20
    mem_lim = parse_q(lim.get("memory"), False)
    key = f"{name}/{c['name']}"
    cpu = cpu_req * jitter(key + "cpu", 0.2, 0.9)
    mem = mem_req * jitter(key + "mem", 0.4, 0.9)
    if name.startswith("indexer") and mem_lim:
        mem = mem_lim * jitter(key, 0.91, 0.95)  # near its limit
    elif name.startswith("web-"):
        mem = mem_req * jitter(key, 1.3, 1.7)  # above its request
    elif name.startswith("node-agent"):
        cpu = cpu_req * 0.04  # mostly unused request
    elif name.startswith("payment-api-") and CONTEXT.endswith("prod"):
        cpu = cpu_req * jitter(key, 1.1, 2.5)
    return {"cpu": f"{int(cpu * 1e6)}n", "memory": f"{int(mem / 1024)}Ki"}


def pod_metrics(ns_filter=None):
    pods, _ = refresh()
    now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    items = []
    for p in pods:
        if p.get("status", {}).get("phase") != "Running":
            continue
        if ns_filter and p["metadata"]["namespace"] != ns_filter:
            continue
        running = {s["name"] for s in p["status"].get("containerStatuses", []) if "running" in s.get("state", {})}
        containers = [
            {"name": c["name"], "usage": container_usage(p, c)}
            for c in p["spec"]["containers"] if c["name"] in running
        ]
        if not containers:
            continue
        items.append({
            "metadata": {"name": p["metadata"]["name"], "namespace": p["metadata"]["namespace"],
                         "creationTimestamp": now},
            "timestamp": now, "window": "15s", "containers": containers,
        })
    return {"kind": "PodMetricsList", "apiVersion": GV, "metadata": {}, "items": items}


def node_metrics():
    pods, nodes = refresh()
    now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    items = []
    for n in nodes:
        name = n["metadata"]["name"]
        cpu = 0.0
        mem = 0.0
        for p in pods:
            if p.get("spec", {}).get("nodeName") != name or p.get("status", {}).get("phase") != "Running":
                continue
            for c in p["spec"]["containers"]:
                u = container_usage(p, c)
                cpu += float(u["cpu"][:-1]) / 1e6
                mem += float(u["memory"][:-2]) * 1024
        mem += 600 * 2**20  # system overhead
        cpu += 120
        items.append({
            "metadata": {"name": name, "creationTimestamp": now},
            "timestamp": now, "window": "15s",
            "usage": {"cpu": f"{int(cpu * 1e6)}n", "memory": f"{int(mem / 1024)}Ki"},
        })
    return {"kind": "NodeMetricsList", "apiVersion": GV, "metadata": {}, "items": items}


RESOURCES = {
    "kind": "APIResourceList", "apiVersion": "v1", "groupVersion": GV,
    "resources": [
        {"name": "nodes", "singularName": "", "namespaced": False, "kind": "NodeMetrics", "verbs": ["get", "list"]},
        {"name": "pods", "singularName": "", "namespaced": True, "kind": "PodMetrics", "verbs": ["get", "list"]},
    ],
}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, obj, code=200):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = self.path.split("?")[0].rstrip("/")
        base = "/apis/" + GV
        if path == base:
            return self.send_json(RESOURCES)
        if path == base + "/pods":
            return self.send_json(pod_metrics())
        if path == base + "/nodes":
            return self.send_json(node_metrics())
        if path.startswith(base + "/namespaces/") and path.endswith("/pods"):
            return self.send_json(pod_metrics(path.split("/")[5]))
        if path in ("/healthz", "/readyz", "/livez"):
            return self.send_json({"status": "ok"})
        return self.send_json({"kind": "Status", "apiVersion": "v1", "status": "Failure", "code": 404}, 404)


def main():
    server = ThreadingHTTPServer((BIND, PORT), Handler)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(CERT, KEY)
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
    print(f"fake metrics for {CONTEXT} on {BIND}:{PORT}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
