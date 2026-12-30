# Pre-auth fuzzing (the bytes a peer sends before it is trusted)

Three `cargo-fuzz` targets feed untrusted wire bytes to the decoders the
network surfaces run before any authentication:

| Target | Input is | Fed to |
| --- | --- | --- |
| `packstream_decode` | one Bolt PackStream value (the payload of a message) | `relate_bolt::packstream::decode` |
| `packstream_roundtrip` | the same bytes | decode, then encode, then decode: the encoding of a decoded value must be a fixed point |
| `mcp_message` | one MCP JSON-RPC body (UTF-8 only) | `relate_mcp::McpServer::handle_message` over a read-only in-memory store |

A finding is a panic, a hang (`-timeout=30`), or live heap above the bound of
the open-path fuzz crate (`relate_open_fuzz::bounded`: 64 x the input length
+ 32 MiB). The Bolt handshake and chunk reader are private to `relate-bolt`,
so the targets reach the public decoders only.

The MCP server is built with `feedback_config_dir` pinned to a fresh empty
per-process directory and `RELATE_PREVIEW` asserted unset: a `submit_feedback`
input finds no consent grant, so it never reads or writes the host's config
dir and never reaches the send path (`cargo test --lib` covers it).

## Seeds

`seeds/` holds real messages built with the codec's constructors: Bolt payloads
as hex text (so the diff stays text) and the MCP bodies the transport tests
send. `cargo test --lib` fails when a committed seed no longer matches the
codec; `cargo test --lib -- --ignored rewrite_the_committed_seeds` rewrites
them. `./seeds.sh [OUT]` expands them into one corpus directory per target
(default `./corpus`).

## Layout and lock

This crate belongs to the surfaces, like `relate-ffi`'s: it depends on
`relate-bolt` and `relate-mcp` by path, and the engine's fuzz crate
(`relate/relate/fuzz`) depends on no surface. It is detached from the
workspace (an empty `[workspace]`) and has its own `Cargo.lock`, which must
be the workspace lock plus only the harness crates
(`scripts/check_fuzz_lock.py`; repair with `--reseed`).

## Run

Needs a nightly toolchain and `cargo-fuzz` (Linux; see the engine crate's
README for the arm64 macOS note):

```
cd surfaces/relate-serve/fuzz
./seeds.sh
cargo +nightly fuzz run packstream_decode corpus/packstream_decode -- -max_total_time=300
```

The nightly lane is the `surface-fuzz` job of
`.github/workflows/plan-work-fuzz-nightly.yml` (300 s per target; report only).
