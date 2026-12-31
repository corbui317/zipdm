# zipdm against Chrome

## Method

`scripts/bench.mjs` downloads the same files with the engine (`engine/examples/bench.rs`, release build) and with headless Chrome, five times each, taking turns at going first, and reports the median. Every file is checked by its SHA-256.

```sh
cargo build --release -p zipdm-engine --example bench && node scripts/bench.mjs
```

The "Stage 1 measurements" workflow runs it on GitHub's Windows and macOS machines.

What the numbers do and don't cover:

- Local files come from a server inside the script, which can limit each connection, the whole line, or both.
- zipdm's time runs from adding the links until the last file is finished, including flushing it to disk. Chrome's runs from opening a tab per link until the last download completes. Neither includes starting the program. This matters most on very short runs.
- The engine is timed, not the app window.
- Public servers may give Chrome HTTP/2 or 3; zipdm uses HTTP/1.1 by design, one connection per stream.
- GitHub's machines sit in a data centre, so these are not a home connection's numbers.

## Windows results, 31 December 2026

`windows-latest`, seconds (lower is better).

| Files | zipdm | Chrome |
| --- | --- | --- |
| 500 MB, no limit | 3.24 | 4.29 |
| 50 MB, 5 MB/s per connection | 1.41 | 10.29 |
| 50 MB, 10 MB/s line | 5.01 | 5.05 |
| 6 × 20 MB, 5 MB/s per connection, 40 MB/s line | 3.62 | 4.42 |
| [node-v22.11.0.tar.gz from nodejs.org](https://nodejs.org/dist/v22.11.0/node-v22.11.0.tar.gz) | 0.90 | 1.33 |

zipdm was at least as fast on every file measured. Two other public files (on `proof.ovh.net` and `ash-speed.hetzner.com`) could not be compared because Chrome did not finish them within two minutes.

## macOS results, 31 December 2026

`macos-15` (Apple Silicon), seconds.

| Files | zipdm | Chrome |
| --- | --- | --- |
| 500 MB, no limit | 0.42 | 3.85 |
| 50 MB, 5 MB/s per connection | 1.29 | 10.02 |
| 50 MB, 10 MB/s line | 4.93 | 4.94 |
| 6 × 20 MB, 5 MB/s per connection, 40 MB/s line | 2.97 | 4.26 |
| [node-v22.11.0.tar.gz from nodejs.org](https://nodejs.org/dist/v22.11.0/node-v22.11.0.tar.gz) | 0.61 | 2.18 |

zipdm was at least as fast on every file measured. Chrome did not finish the same two public files here either.

## Defaults

The tables below are from Windows. macOS showed the same pattern.

**8 streams per file: kept.**

| Streams per file | 1 | 2 | 4 | 8 | 16 |
| --- | --- | --- | --- | --- | --- |
| 500 MB, no limit | 3.13 | 3.02 | 3.01 | 3.06 | 3.15 |
| 50 MB, 5 MB/s per connection | 10.04 | 5.07 | 2.59 | 1.42 | 0.90 |
| 50 MB, 10 MB/s line | 4.94 | 4.97 | 4.97 | 5.00 | 5.12 |

| Public file (nodejs.org) | 1 | 4 | 8 | 16 |
| --- | --- | --- | --- | --- |
| Seconds | 1.49 | 0.86 | 0.96 | 0.95 |

16 is faster only where a server limits each connection. On the real server, 4, 8 and 16 were much the same on Windows (on macOS 1, 4 and 8 were level and 16 slower), and many servers refuse that many connections.

**3 files at once: kept.**

| Files at once | 1 | 3 | 6 |
| --- | --- | --- | --- |
| 6 × 20 MB, 1 MB/s per connection, 40 MB/s line | 15.59 | 5.67 | 3.60 |

Running more files helps only while the line has room to spare, as in this case, chosen so that it does. It is adjustable in the app.
