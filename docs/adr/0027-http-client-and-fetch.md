# ADR 0027: An HTTP client library, and `fetch`

- Status: accepted (M23)
- Date: 2026-10-04

## Context

M22 gave user programs TCP connections through the network service, each
on a channel of its own, carrying data in pieces of at most 255 bytes
(ADR 0026). M23 adds an HTTP/1.1 client and a program that fetches
`http://` URLs, to the console or to `/disk`.

User programs have no heap, a 16 KiB stack, and at most 48 pages. The
acceptance asks for:
- small and multi-segment resources from a controlled server;
- a response saved to the persistent volume and its bytes verified;
- oversized heads, invalid chunk framing, conflicting lengths, and a
  response timeout rejected safely.

## Decision

### The protocol in a library, not in the service

HTTP is a client's business: `netd` carries bytes and knows nothing of it.
`http-client` (`system/networking/http`) is a `no_std` library with no
dependencies and no allocation:

- **URLs:** `http://host[:port][/path]`, where the host is letters,
  digits, dots, and hyphens, and the port is 1–65535. The path is
  printable ASCII; a fragment is dropped. At most 250 bytes. Another
  scheme is `NotHttp`, so `https://` is told apart from a typo.
- **The request:** always the same shape: `GET`, `HTTP/1.1`, `Host`
  (with the port unless 80), `User-Agent: axiom-fetch/0.1`, `Accept: */*`,
  and `Connection: close`. One request per connection; no keep-alive.
- **The response parser** takes bytes in pieces of any size and emits
  events (`Head`, `Data`, `End`) to a sink. It never holds more than the
  head, and the body is never buffered.
  - **The head:** at most 4 KiB, at most 32 header lines, each ending in
    CRLF. The status line is `HTTP/1.0` or `HTTP/1.1`, a three-digit code
    from 200 to 599, and a reason. Header names are tokens; obsolete line
    folding is refused.
  - **The body's length** comes from exactly one source:
    - `Transfer-Encoding: chunked`; any other coding is
      `UnsupportedEncoding`;
    - one `Content-Length` (repeats must agree);
    - otherwise, the close.

    A length together with chunked coding is `ConflictingLength`, as are
    two different lengths. 204 and 304 have no body.
  - **Chunks:** a hex size with at most 15 digits, optional extensions
    (skipped), a size line of at most 64 bytes, and CRLF after the data.
    Trailers are taken under the same head limits, then ignored.
  - **The end:** a framed body that the connection closes early is
    `Truncated`. Bytes after the end of the response are `ExcessData`. A
    body over the caller's limit is `BodyTooLarge`.
  - **Cancellation:** a sink returning `false` stops the parser
    (`Stopped`), and it takes nothing more.

  Every error is final until `reset`.

### `fetch`, a client of the network service

`fetch <url> [file]` (`system/utilities/fetch`) runs in four steps:

1. It resolves the host (`RESOLVE`) unless the host is an address.
2. It opens a connection (`OPEN`), retrying a `Busy` send carrying the
   connection's endpoint (X5, ADR 0026).
3. It sends the request in `DATA` messages.
4. It feeds every `DATA` message to the parser until `CLOSE`.

It reads until `CLOSE` even after a complete body, so excess data is
caught. Its rules:

- **Bounded:**
  - the body is at most 16 MiB;
  - lookups and opening each have a 500-tick (5 s) timeout;
  - 500 ticks without a message is `timed out`, and closing the
    connection's channel then aborts it (a RST).
- **Not 2xx is a failure:** it prints the status and reason (and a
  redirect's location, not followed) and exits 1. Following redirects can
  come with a reason to.
- **Saving:** the body goes to `file.part`, created with `EXCLUSIVE` (so
  it never writes into an existing file). Only a complete 2xx response is
  renamed over `file` (ADR 0018 replaces a target in one step), and the
  directory is synced before `saved N bytes` is printed. On any failure
  the `.part` file is removed and `file` is untouched. The length check is
  the parser's: a framed body must end exactly at its length or last
  chunk.
- **Exit status:** 0 for a complete 2xx response, 1 for any failure, 2
  for usage. Every failure is one line, `fetch: URL: why`.

The parser (which holds the 4 KiB head) is a `Static`, filled in place, so the stack
holds only the message buffers.

### `netpeer` serves HTTP on port 80

`netpeer` (ADR 0023) answers one request per connection on port 80. It
checks that the request is exactly what `fetch` sends, answers by path,
and closes:

| path | response |
|---|---|
| `/small.txt` | 200, 19 bytes |
| `/big.bin` | 200, 20,000 bytes (many segments) |
| `/chunked.txt` | 200, chunked (an extension, a trailer) |
| `/close.txt` | 200, ended by the close |
| `/redirect` | 301 to `/small.txt` |
| `/missing` (and any other path) | 404 |
| `/huge-header` | a header line over 4 KiB |
| `/many-headers` | 40 header lines |
| `/bad-chunk` | a chunk size that is not hex |
| `/conflict` | two different lengths |
| `/te-and-length` | a length and chunked coding |
| `/short` | a length of 1,000, then 10 bytes and the close |
| `/silent` | nothing |

Its host tests run the guest's own parser on every path.

### Tests

- **Host:** `http-client` (7 tests):
  - URLs and the exact request;
  - every framing split at every byte;
  - the head, and 28 bad responses, each by its reason;
  - reset;
  - 30,000 damaged responses that end without a panic.

  `netpeer` gains 3 tests (19 in all).
- **`http` (QEMU, 13 checks):** `fetch` runs exactly as `usermode` runs it,
  on a fresh writable volume:
  - a small resource;
  - 20,000 bytes and a chunked body, saved and read back exactly;
  - a body ended by the close;
  - a URL by address replacing an existing file;
  - every refusal in the table, plus `https://`, a malformed URL, an
    unknown host, and usage;
  - a failed save leaves no file and no `.part`, and an existing file
    unchanged;
  - counts at baseline.

  The harness checks the printed lines and the peer's log for every
  request. The host lists the saved files' sizes and finds the volume
  clean.
- **`ping`** (interactive) runs `fetch` through `sh`.

## Consequences

- **What now exists:** HTTP/1.1 downloads from on-link servers (any
  server the router reaches since M26, ADR 0030), streamed
  to the console or saved whole to `/disk`. The kernel and `netd` did not
  change.
- **Limits:**
  - plain HTTP, one request per connection, GET only;
  - no redirects, cookies, compression, authentication, proxies, or
    HTTP/2;
  - `fetch` is not curl-compatible;
  - throughput is low (TCP's 4 KiB buffers and per-tick polling, ADR
    0026);
  - a leftover `file.part` (from a crash or a reset) makes saving to
    `file` fail until it is removed;
  - the body limit is 16 MiB, and `/disk`'s free space is checked only by
    the writes.
- **M25** (after M24's wall-clock time and entropy) puts TLS between
  `fetch` and the connection, using the same parser for HTTPS.
