catcord-proxy - minimal HTTPS MITM proxy (proof of concept)
============================================================

What it is
----------
A small local HTTP/1.1 CONNECT proxy written in Rust. By default it only
tunnels traffic byte-for-byte. For explicitly configured hosts it terminates
TLS with a locally minted certificate and forwards each HTTP request over a
fresh upstream TLS connection.

For POST/PATCH requests to Discord message endpoints
  /channels/<id>/messages
  /channels/<id>/messages/<mid>
with a JSON body, the body is buffered, "content" is rewritten (custom emoji
tags such as <:cat:12345> become CDN links), and the request is re-serialized
with a corrected Content-Length. Everything else streams through untouched.
Responses stream back unchanged.

Only use this on machines and accounts you control. Intercepting TLS is
exactly what it sounds like.

Layout
------
  Cargo.toml
  README.txt
  .cargo/config.toml       sandbox build helper (see "Build notes")
  .cargo/cc-wrapper.sh     sandbox build helper
  src/lib.rs               library root, crypto provider setup
  src/ca.rs                local CA, per-SNI leaf minting and cache
  src/proxy.rs             CONNECT listener, tunnel, TLS MITM, forwarding
  src/rewrite.rs           Discord path matching and message rewriting
  src/bin/main.rs          CLI
  tests/e2e.rs             local TLS origin + proxy + TLS client tests

Build and test
--------------
  cargo test               # no internet needed
  cargo build --release

The sandbox's /tmp is a small tmpfs. If a build runs out of space, point the
target directory at a disk-backed location, for example:
  CARGO_TARGET_DIR=/var/tmp/catcord-proxy-target cargo build --release

Run
---
  cargo run --release -- --port 8080 --data-dir ./catcord-proxy-data \
      --intercept discord.com

Options:
  -p, --port <PORT>        loopback port (default 8080)
      --data-dir <DIR>     where ca.pem/ca.key live (default ./catcord-proxy-data)
      --intercept <HOST>   intercept CONNECTs to HOST (repeatable; default none)

On first run the proxy creates:
  <data-dir>/ca.pem        CA certificate (public; trust this in the client)
  <data-dir>/ca.key        CA private key (forced to mode 0600)

Then:
  1. Import ca.pem into the trust store of the client you are testing.
  2. Configure that client to use 127.0.0.1:8080 as its HTTP(S) proxy.
  3. Only hosts listed with --intercept are TLS-terminated. All other
     CONNECTs are plain byte-for-byte tunnels.

The listener refuses non-loopback addresses.

Rewriting
---------
rewrite_message_body in src/rewrite.rs:
  - parses the JSON body,
  - replaces every <:name:id> / <a:name:id> in "content" with
    https://cdn.discordapp.com/emojis/<id>.png (or .gif when animated),
  - re-serializes the object.
The proxy then sets Content-Length to the new body length and drops
Transfer-Encoding.

Tests
-----
tests/e2e.rs starts a local TLS origin with a self-signed certificate and an
echo endpoint, starts the proxy with that host in the intercept list, and
connects a TLS client that trusts the proxy CA (SNI "localhost"). It asserts:
  - POST /channels/42/messages {"content":"hi <:cat:12345>"} arrives at the
    origin rewritten, with a matching Content-Length;
  - a GET passes through with method/path/body intact;
  - a CONNECT to a non-intercepted host is tunnelled byte-for-byte;
  - ca.key has mode 0600.

Build notes for this sandbox
---------------------------
The only C compiler here is zig's clang wrapper, which rejects Rust's
"x86_64-unknown-linux-gnu" triple. .cargo/config.toml therefore points CC at
.cargo/cc-wrapper.sh, which rewrites the triple to "x86_64-linux-gnu" and
delegates to cc. On a normal machine with gcc/clang, delete .cargo/config.toml
(and the wrapper) or override CC yourself.
