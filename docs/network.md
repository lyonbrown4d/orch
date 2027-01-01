# Service DNS and HTTP ingress

Both listeners are opt-in and share the latest service route snapshot. Enable them on a controller with Services enabled. Configure distinct client and administrator credentials in `ORCH_TOKEN` and `ORCH_ADMIN_TOKEN` before starting the server.

```sh
orch-server --dns 127.0.0.1:5354 --ingress 127.0.0.1:8080
```

## Service DNS

DNS binds UDP and TCP on the same port. Service addresses use A and AAAA records with a five-second TTL. Duplicate IPs are removed. A query with no matching address family returns an empty answer. When the UDP answer would exceed the negotiated size the client should retry over TCP.

The resolver gives priority to local service records. It never forwards names under `.orch`. No upstream is enabled by default. For a workstation or private network set these optional environment variables before starting the server.

| Variable | Value |
| --- | --- |
| `ORCH_DNS_UPSTREAMS` | One to three explicit, comma-separated `IP:port` resolvers such as `10.0.0.53:53,[fd00::53]:53`. Never point them back at orch. |
| `ORCH_DNS_CLIENTS` | Additional comma-separated client CIDRs such as `10.20.0.0/24,fd00:1234::/64`. Only loopback, private IPv4 and IPv6 unique-local ranges are accepted. Loopback is always allowed. |

The client ACL applies to forwarding only. Restrict who can reach service records with the listen address and firewall. A client outside the forwarding ACL receives REFUSED for an external name when forwarding is configured. Only recursive IN queries are forwarded. ANY and zone transfers are refused. Each upstream gets a two-second deadline. A truncated upstream UDP reply is retried over TCP. If all resolvers fail, the server returns SERVFAIL. This is a forwarding resolver with no DNSSEC validation or response cache.

## HTTP routing

Ingress matches the HTTP Host without the port, then the longest matching path at a segment boundary. For example, a route for `shop.example.com` and `/api` sends `/api/cart?items=2` to `/cart?items=2`. The root prefix `/` keeps the original path. Equal routes share a round-robin pool of healthy endpoints. A matching empty pool returns 503. Unmatched requests return 404.

The proxy streams HTTP/1.1 and supports WebSocket upgrades. Backend connections are plaintext HTTP on the configured service network. Client-supplied forwarding metadata is replaced. The backend connection timeout is five seconds and the response-header deadline is 60 seconds.

## Ingress TLS

With no TLS settings, the ingress listener serves plaintext HTTP. Choose exactly one TLS configuration below to serve HTTPS instead on that same listener. It does not add a second plaintext port or automatically redirect requests. These settings apply to the service ingress only. They do not secure the management API or peer traffic.

**Existing certificate.** Set `ORCH_INGRESS_TLS_CERT` to a PEM chain file with the leaf certificate first and `ORCH_INGRESS_TLS_KEY` to its matching unencrypted PEM private key. Restrict key-file permissions to the service account. Restart after replacing the files. The management API uses its own `ORCH_TLS_CERT` and `ORCH_TLS_KEY` settings.

**Automatic issuance and renewal.** Enable the [rustls-acme](https://docs.rs/rustls-acme/0.14.1/rustls_acme/) TLS-ALPN-01 flow with explicit names. The example uses Let's Encrypt staging. Starting the service with this configuration contacts the CA and requests a certificate for the listed domains. Only use domains you control.

```sh
export ORCH_ACME_DOMAINS=shop.example.com,api.example.com
export ORCH_ACME_CACHE=/var/lib/orch/acme-staging
export ORCH_ACME_EMAIL=ops@example.com
export ORCH_ACME_PRODUCTION=false
orch-server --allow-remote --ingress 0.0.0.0:443
```

Point the public DNS records to this host. Forward public TCP 443 directly to the TLS listener with ALPN preserved. The local port may be unprivileged when a layer-four proxy forwards 443. Use one issuance owner for a domain set. Wildcard and IP names are not accepted. Domain names are never taken from HTTP requests.

`ORCH_ACME_CACHE` is required. Persist the private directory across restarts. Restrict it to the service account (0700 on Unix). It holds the account and private certificate material. The optional contact is a plain email address. The production flag defaults to `false`, which issues untrusted staging certificates. Set it to `true` and use a separate private cache after validating staging. Check server logs for issuance and renewal failures. TLS connections can fail until a valid certificate is available. The listener never downgrades to plaintext during issuance.
