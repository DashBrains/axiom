# Security policy

Axiom is a pre-1.0 prototype. Do not use it in production or with sensitive data.

## Supported versions

Only the latest release receives security fixes.

## Reporting a vulnerability

Report security issues privately through [GitHub private vulnerability reporting](https://github.com/DashBrains/axiom/security/advisories/new). Do not open a public issue.

The project offers no bug bounty and makes no response-time commitment.

## Known issues

In 0.7.0 and earlier releases, a malicious local program can stall `netd` or
`wcd` by keeping a copy of a receive endpoint that it handed over. Other clients
can then wait without limit. Axiom 0.8.0 no longer has this fault,
because a service gets the only reader of each channel
([ADR 0046](docs/adr/0046-handles-and-messages.md)). With those releases, run
only programs you trust.

The same advice stays for 0.8.0, because there are no quotas yet. A local program
can keep others from being served. It can take all client places of `netd` or
`wcd`, both TCP connections of `netd`, or the memory for messages that all
programs share. It can also keep other programs from starting, because it can take
almost all memory. A few programs together can take all threads, kernel objects,
or wait set entries.

`fetch` connects over HTTPS with `embedded-tls` 0.19.0, which depends on `crypto-bigint` 0.5.5. Some operations in that version that should take constant time can depend on secret values (RUSTSEC-2026-0387). In Axiom this affects the P-256 key that `fetch` creates for each connection. No released version of `embedded-tls` can use the fixed `crypto-bigint` 0.7.6. [ADR 0031](docs/archive/adr/0031-https-to-public-sites.md) has the details.
