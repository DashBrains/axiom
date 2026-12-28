# Security policy

Axiom is a pre-1.0 prototype. Do not use it in production or with sensitive data.

## Supported versions

Only the latest release receives security fixes.

## Reporting a vulnerability

Report security issues privately through [GitHub private vulnerability reporting](https://github.com/DashBrains/axiom/security/advisories/new). Do not open a public issue.

The project offers no bug bounty and makes no response-time commitment.

## Known issues

A malicious local program can stall `netd` and `wcd`, the two services that accept client channels:

- The kernel lets a program keep a copy of the channel end it hands to a service. If the program reads a queued message first, the service waits for a message that is gone.
- A program can connect both ends of one channel as two clients. The service then answers its own replies, and other clients can wait without limit.

Both need changes to the kernel interface, which are planned. Until then, run only programs you trust.

`fetch` connects over HTTPS with `embedded-tls` 0.19.0, which depends on `crypto-bigint` 0.5.5. Some operations in that version that should take constant time can depend on secret values (RUSTSEC-2026-0387). In Axiom this affects the P-256 key that `fetch` creates for each connection. No released version of `embedded-tls` can use the fixed `crypto-bigint` 0.7.6. [ADR 0031](docs/archive/adr/0031-https-to-public-sites.md) has the details.
