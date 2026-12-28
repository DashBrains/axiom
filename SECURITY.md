# Security policy

Axiom is a pre-1.0 prototype. Do not use it in production or with sensitive data.

## Supported versions

Only the latest release receives security fixes.

## Reporting a vulnerability

Report security issues privately through [GitHub private vulnerability reporting](https://github.com/DashBrains/axiom/security/advisories/new). Do not open a public issue.

The project offers no bug bounty and makes no response-time commitment.

## Known issues

`fetch` connects over HTTPS with `embedded-tls` 0.19.0, which depends on `crypto-bigint` 0.5.5. Some operations in that version that should take constant time can depend on secret values (RUSTSEC-2026-0387). In Axiom this affects the P-256 key that `fetch` creates for each connection. No released version of `embedded-tls` can use the fixed `crypto-bigint` 0.7.6. [ADR 0031](docs/adr/0031-https-to-public-sites.md) has the details.
