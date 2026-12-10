# Peer hubs

A peer is a registered llm-hub instance. Its models appear as `<peer>/<model>`.
Peer models do not enter Smart Auto unless the peer is explicitly enabled for Smart Auto.

## Register a peer

```text
llm-hub peer add office https://hub.example [--key KEY] [--smart-auto]
```

The URL uses verified HTTPS. Plain HTTP is allowed for loopback, Tailscale addresses, and `*.ts.net` hosts. Use `--allow-lan` only when the operator explicitly accepts an unencrypted LAN connection.

```text
llm-hub peer list
llm-hub peer test office
llm-hub peer remove office
```

Keys are optional. The CLI and API never print a stored key. An empty key on update keeps the existing key.

The Providers screen supports the same registration flow. Select **Connect another llm-hub**, enter the peer URL, and optionally enter a hub key. The screen requires an explicit checkbox before it allows LAN HTTP. Smart Auto remains off by default.

## Discovery

The hub refreshes peer models in the background. It reads `/healthz`, `/v1/models`, and `/api/providers/health`. Inference requests use only the cached result, so discovery does not add network or disk work to the request path.

A peer failure removes the peer from the next model refresh until a later refresh succeeds. A 401, malformed model response, timeout, or unavailable health endpoint is visible as an unhealthy provider.

## Data policy

The remote model policy comes from `/api/providers/health`. A missing, malformed, or unknown policy becomes `may-train`. A request with `X-LLM-Hub-Data-Policy: no-train` therefore uses only peer models whose cached policy is `no-train`.

The hub forwards the data-policy header to the serving peer.

## Loop protection

The hub forwards `X-LLM-Hub-Hop` and `X-LLM-Hub-Via`. Each peer adds its normalized URL to the Via list. The request stops with an HTTP 508 loop-detection status when the URL is already present or the next edge would exceed two peer hops.

Client-supplied values do not bypass these checks. The serving peer receives values constructed by the registered route.

## Health, quota, and usage

`GET /api/providers/health` exposes cached peer reachability and remote provider health. A request is never held while this endpoint probes a peer.

The serving peer owns remote token and cost accounting. The calling hub records one request with `source=peer`, plus latency and error status, but records zero token and cost totals for that request.
