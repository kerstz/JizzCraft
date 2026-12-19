# Security policy

## Reporting a vulnerability

Please **do not open a public issue**. Open a private security advisory on
GitHub instead (this is the only private channel for now):
[Report a vulnerability](https://github.com/kerstz/JizzCraft/security/advisories/new).

Include what you found, how to reproduce it (with synthetic media only), and
the commit or version. We will acknowledge the report as soon as we can; this is
a small volunteer project, so there is no guaranteed response time.

## Supported versions

JizzCraft is early alpha. Only the latest release and `main` receive fixes.
Older versions receive our thoughts.

For legal, trademark or content requests, see [`LEGAL.md`](LEGAL.md).

## Scope

In scope, for example: anything that makes the **default build** open a network
connection (including through GStreamer, despite the guard in
`crates/media/src/guard.rs`); in the `network` build, a connection before the
user starts a fetch action, an extra listening port, indexer keys, queries or
torrent names leaking into logs, toasts, the database or backups, or a torrent
writing outside the download folder or overwriting a file;
modify/move/delete user media, run a shell command built from a file name, leak
full paths or file names into logs without `JIZZCRAFT_DEBUG=1`, inject SQL
through filters or saved views, or crash on a crafted file in a way that looks
exploitable.

Out of scope: the age gate, boss key, discreet mode and share-safe mode are
conveniences, not security boundaries. The library database and thumbnail cache
are stored in clear **unless you turn on the encrypted vault** (alpha, off by
default: Settings > Privacy, or `jizzcraft-cli vault enable`; issue #13). The
vault is a feature with a written threat model in `docs/vault.md`: it protects
the database, its backups and the thumbnails at rest, not your media files, a
running unlocked machine, RAM and swap, data written in clear before it was
enabled (use full-disk encryption too), `config.json`, `fetch.json` or JSON
exports. There is no passphrase recovery by design. Reports of a way to read
vault content without the passphrase, of a secret reaching a log, toast, error,
argv or environment, or of a conversion that loses data are in scope. Bugs in GStreamer, its plugins or the `image`
decoders themselves should be reported upstream.

## Things to know

- Dependency advisories are checked in CI (`cargo deny`, `cargo audit`). Every
  exception is written down with its reason in `deny.toml`; the same list for
  `cargo audit` is in `.cargo/audit.toml`. Open at the time of writing:
  RUSTSEC-2026-0293, a **memory-corruption** advisory (double free and use
  after free in `ringbuf` 0.4.8 `Consumer::skip`/`clear`, reached through
  `librqbit-utp`, so only in the opt-in `network` build). It needs an element
  whose `Drop` panics, and the only ring buffer `librqbit-utp` 0.7.0 creates
  holds `u8` (no `Drop` at all), so it is not reachable; the exception is to
  be re-examined by 2027-05-11 or when `librqbit-utp` moves to `ringbuf`
  0.5.2 or later. Also four unmaintained notices: `zbus_names`, `zvariant`,
  `zvariant_derive` (Linux accessibility) and `chrono` (through `librqbit-dht`,
  so only in the opt-in `network` build); none is a known vulnerability. CI
  fails on any other advisory, unsound and unmaintained notices included.
  The embedded SQLite is 3.54.1 (RUSTSEC-2026-0459 fixed).
- The OpenSSL that SQLCipher is built against by default is the vendored
  3.6.3 (`openssl-src` 300.6.1, the last of that line `openssl-sys` accepts).
  OpenSSL 3.6.4 and 3.6.5 fix issues in TLS, DTLS, QUIC, CMS, CMP, X.509,
  AEAD one-shot decryption and EC signing; SQLCipher only calls AES-256-CBC,
  HMAC, PBKDF2 and the random generator, so none of them is reachable from
  JizzCraft. Packagers can link the system OpenSSL with `OPENSSL_NO_VENDOR=1`.

- The opt-in `network` build reveals your IP address to the indexers you
  configure and to BitTorrent peers, trackers and DHT nodes. Use the `proxy`
  setting (SOCKS5) or a VPN if that matters. Files it downloads are parsed by
  GStreamer without a sandbox like any other. What you download is your
  responsibility.

- Threat-model pointers for the network build. Sources and resolvers are
  user-supplied and untrusted in what they *return*: addresses are checked for
  loopback and LAN targets (including DNS rebinding) in `crates/fetch/src/sources.rs`
  and `crates/fetch/src/service/proxy.rs`; the `require_proxy` kill switch is
  audited across every entry point by `crates/fetch/tests/security.rs` and
  exercised against a mock SOCKS5 server in `crates/fetch/tests/socks5_mock.rs`;
  secrets are scanned for in every error path by the same suite; resolver
  programs that anyone could modify are refused (`crates/fetch/src/resolver.rs`,
  see "Sandboxing a resolver" in `docs/streaming.md`). A resolver you install
  still runs as you. Resolver output is classified into fixed keywords and
  sentences and then dropped (stderr is read up to 64 KiB, never stored or
  logged); a page's video is never written to disk by the resolver path (no
  `.part` file); and the `--proxy {proxy}` placeholder hands the resolver the
  `socks5h://` proxy, with the kill switch counting it as proxy-aware. Tests:
  `crates/fetch/tests/resolver_faults.rs`.

- Every imported video is parsed by the system GStreamer plugins to make its
  thumbnail, without a sandbox. Keep GStreamer up to date, and treat files from
  untrusted sources the way you would in any media player.
- `--bench-gst-play` launches the external `gst-play-1.0`, which the network
  guard does not cover.
