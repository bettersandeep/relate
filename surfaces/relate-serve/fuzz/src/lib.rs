//! Pre-auth network decoders: the bytes a peer sends before it is trusted.
//!
//! * Bolt PackStream (`relate_bolt::packstream`): every Bolt message, the
//!   HELLO that carries the credentials included, is decoded from untrusted
//!   bytes by this one codec.
//! * MCP JSON-RPC (`relate_mcp::McpServer::handle_message`): the body of one
//!   HTTP request or one stdio line, parsed and dispatched into the tools.
//!
//! Each target runs under the counting allocator of the open-path fuzz crate
//! (`relate_open_fuzz::bounded`, one memory bound for every fuzz lane): a panic, a
//! hang or live heap above the bound is a finding.

use std::sync::OnceLock;

use relate_bolt::packstream::{decode, encode};

use relate_open_fuzz::bounded;

/// Decode `data` as one PackStream value. A refusal is the expected answer to
/// hostile bytes; only a panic, a hang or the bound are findings.
pub fn packstream_decode(data: &[u8]) {
    bounded(data.len(), || {
        let _ = decode(data);
    });
}

/// The decode → encode → decode property. A value the decoder accepted must
/// encode (the two directions share their depth and size limits), and the
/// encoding must be a fixed point: decoding it and encoding the result gives
/// the same bytes. Bytes, not `Pack` equality, because a decoded `NaN` is not
/// equal to itself and the encoder writes the canonical form of every width.
pub fn packstream_roundtrip(data: &[u8]) {
    bounded(data.len(), || {
        let Ok(value) = decode(data) else { return };
        let first =
            encode(&value).unwrap_or_else(|e| panic!("a decoded value does not re-encode: {e}"));
        let again = decode(&first)
            .unwrap_or_else(|e| panic!("the encoding of a decoded value does not decode: {e}"));
        let second =
            encode(&again).unwrap_or_else(|e| panic!("a re-decoded value does not re-encode: {e}"));
        assert_eq!(first, second, "decode -> encode is not a fixed point");
    });
}

/// The fresh, empty, per-process directory the MCP server's feedback state
/// lives in (created once; the process id keeps parallel lanes apart).
fn feedback_scratch_dir() -> &'static std::path::Path {
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("relate-fuzz-feedback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the feedback scratch directory is created");
        dir
    })
}

/// The one read-only MCP server every input is sent to: an in-memory store
/// and the default config with writes refused, so no input changes the state
/// the next one meets.
fn mcp_server() -> &'static relate_mcp::McpServer {
    static SERVER: OnceLock<relate_mcp::McpServer> = OnceLock::new();
    SERVER.get_or_init(|| {
        // `Database::open` reads RELATE_PREVIEW from the process environment: a
        // lane that exported it would fuzz a different dialect than the product.
        relate::test_opts::assert_preview_unset();
        let db = relate::Database::open(":memory:").expect("an in-memory store opens");
        let config = relate_mcp::McpServerConfig {
            read_only: true,
            // `submit_feedback` resolves its consent receipt and report store
            // from this directory, and sends a report only when it holds a live
            // consent grant. Pinned to a fresh empty directory, no grant can be
            // found: a fuzz input never reads or writes the host's config dir
            // and never reaches the feedback network path.
            feedback_config_dir: Some(feedback_scratch_dir().to_path_buf()),
            // A call may name its own `timeout_seconds` (0 meaning no bound): the
            // ceiling keeps the input from owning the statement deadline, so a
            // slow statement ends as a refusal, not as a libFuzzer hang.
            statement_timeout: relate::TimeoutPolicy::from_secs(2, 2),
            ..relate_mcp::McpServerConfig::default()
        };
        relate_mcp::McpServer::new(db, config).expect("the default MCP config is valid")
    })
}

/// Send `data` as one JSON-RPC message body. Bytes that are not UTF-8 never
/// reach the dispatcher (an HTTP body and a stdio line are both `String`s),
/// so they are skipped here, not fed through a lossy conversion.
pub fn mcp_message(data: &[u8]) {
    let Ok(body) = std::str::from_utf8(data) else {
        return;
    };
    let server = mcp_server();
    bounded(data.len(), || {
        let _ = server.handle_message(body);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_bolt::packstream::Pack;

    /// One message payload as the decoder sees it: the structure, unchunked.
    fn struct_msg(tag: u8, fields: Vec<Pack>) -> Vec<u8> {
        encode(&Pack::Struct { tag, fields }).expect("a test message encodes")
    }

    /// Messages a client sends, built with the codec's own constructors the
    /// way the protocol tests do (HELLO with credentials, RUN, PULL, GOODBYE).
    fn bolt_messages() -> Vec<Vec<u8>> {
        let hello = Pack::Map(vec![
            (
                Pack::String("user_agent".into()),
                Pack::String("fuzz/1".into()),
            ),
            (Pack::String("scheme".into()), Pack::String("basic".into())),
            (
                Pack::String("principal".into()),
                Pack::String("neo4j".into()),
            ),
            (
                Pack::String("credentials".into()),
                Pack::String("secret".into()),
            ),
        ]);
        let run_params = Pack::Map(vec![(
            Pack::String("xs".into()),
            Pack::List(vec![
                Pack::Int(1),
                Pack::Float(2.5),
                Pack::Null,
                Pack::Bool(true),
                Pack::Bytes(vec![1, 2, 3]),
            ]),
        )]);
        vec![
            struct_msg(0x01, vec![hello]),
            struct_msg(
                0x10,
                vec![
                    Pack::String("RETURN $xs".into()),
                    run_params,
                    Pack::Map(vec![]),
                ],
            ),
            struct_msg(
                0x3F,
                vec![Pack::Map(vec![(Pack::String("n".into()), Pack::Int(-1))])],
            ),
            struct_msg(0x02, vec![]),
        ]
    }

    #[test]
    fn the_roundtrip_property_holds_on_real_messages_and_every_prefix() {
        for message in bolt_messages() {
            assert!(decode(&message).is_ok(), "a seed message decodes");
            packstream_roundtrip(&message);
            for cut in 0..message.len() {
                packstream_roundtrip(&message[..cut]);
                packstream_decode(&message[..cut]);
            }
        }
    }

    /// Every seed file with its bytes: the messages above, by name.
    fn seed_files() -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for (i, message) in bolt_messages().into_iter().enumerate() {
            // Hex text, not raw bytes: a binary file in the diff breaks the
            // PR classifier's UTF-8 reading of it.
            let hex: String = message.iter().map(|b| format!("{b:02x}")).collect();
            files.push((
                format!("packstream/{i:02}-message.hex"),
                format!("{hex}\n").into_bytes(),
            ));
        }
        for (i, body) in MCP_SEEDS.iter().enumerate() {
            files.push((
                format!("mcp_message/{i:02}-request.json"),
                body.as_bytes().to_vec(),
            ));
        }
        files
    }

    fn seed_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds")
    }

    /// The committed seed corpora are these very messages: a codec change that
    /// alters a message's bytes fails here until the seeds are rewritten with
    /// `cargo test --lib -- --ignored rewrite_the_committed_seeds`.
    #[test]
    fn the_committed_seeds_are_the_messages_the_tests_send() {
        for (name, bytes) in seed_files() {
            let path = seed_root().join(&name);
            let on_disk = std::fs::read(&path).unwrap_or_else(|e| {
                panic!(
                    "seed {} is missing ({e}): rewrite the committed seeds",
                    path.display()
                )
            });
            assert_eq!(
                on_disk, bytes,
                "seed {name} is stale: rewrite the committed seeds"
            );
        }
    }

    /// Regeneration, kept out of the check above so that check cannot pass by
    /// writing what it then reads.
    #[test]
    #[ignore = "rewrites the committed seeds; run by hand after a codec change"]
    fn rewrite_the_committed_seeds() {
        for (name, bytes) in seed_files() {
            let path = seed_root().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    /// This crate is detached from the workspace and builds unoptimised in a
    /// test, where the decoder's frames at the depth limit outgrow the 2 MiB
    /// of a test thread; the fuzz binaries are optimised, and the product's
    /// connection threads carry the engine's worker stack.
    fn on_a_big_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(f)
            .expect("spawn the big-stack thread")
            .join()
            .expect("the big-stack body panicked");
    }

    #[test]
    fn hostile_headers_are_refused_not_followed() {
        on_a_big_stack(hostile_headers);
    }

    fn hostile_headers() {
        // A map and a list that claim 2^32 entries and a string of 2^32 bytes
        // (each must end in a refusal), and the nest below.
        // 1000 one-element lists around a null: well-formed, past the depth
        // limit, so the refusal is the depth cap and not a truncation. The
        // same shape ten deep is accepted.
        let mut nested = vec![0x91; 1000];
        nested.push(0xC0);
        let mut shallow = vec![0x91; 10];
        shallow.push(0xC0);
        assert!(decode(&shallow).is_ok(), "ten nested lists decode");
        let hostile: [&[u8]; 4] = [
            &[0xD6, 0xFF, 0xFF, 0xFF, 0xFF],
            &[0xDA, 0xFF, 0xFF, 0xFF, 0xFF],
            &[0xD2, 0xFF, 0xFF, 0xFF, 0xFF],
            &nested,
        ];
        for bytes in hostile {
            assert!(decode(bytes).is_err(), "{bytes:02x?} must be refused");
            packstream_decode(bytes);
            packstream_roundtrip(bytes);
        }
    }

    #[test]
    fn the_read_seed_reaches_the_tool_not_the_argument_check() {
        let answer = mcp_server()
            .handle_message(MCP_SEEDS[3])
            .expect("a request is answered");
        assert!(
            !answer.contains("isError\":true"),
            "read_cypher seed was refused: {answer}"
        );
        assert!(
            answer.contains(r#"\"rows\":[{\"n\":1}]"#),
            "RETURN 1 AS n is answered: {answer}"
        );
    }

    /// The ambient config directories a feedback call could resolve without
    /// the pin, as (path, entry names) so a write shows up as a difference.
    fn ambient_feedback_state() -> Vec<(std::path::PathBuf, Vec<String>)> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from);
        let mut roots: Vec<std::path::PathBuf> = Vec::new();
        roots.extend(xdg.map(|d| d.join("relate")));
        roots.extend(home.clone().map(|d| d.join(".config").join("relate")));
        roots.extend(home.map(|d| d.join("Library/Application Support/relate")));
        roots
            .into_iter()
            .map(|dir| {
                let mut names: Vec<String> = std::fs::read_dir(&dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| format!("{:?}", e.path()))
                    .collect();
                names.sort();
                (dir, names)
            })
            .collect()
    }

    #[test]
    fn a_feedback_call_never_touches_the_hosts_config_dir_or_sends() {
        let before = ambient_feedback_state();
        let answer = mcp_server()
            .handle_message(MCP_SEEDS[9])
            .expect("a request is answered");
        assert!(
            answer.contains("isError\":true"),
            "with no consent grant in the scratch dir the report is refused, never sent: {answer}"
        );
        assert_eq!(
            before,
            ambient_feedback_state(),
            "a fuzz input changed the host's config dir"
        );
        let scratch = feedback_scratch_dir();
        assert!(
            scratch.starts_with(std::env::temp_dir()),
            "the feedback state lives under the temp dir"
        );
    }

    #[test]
    fn mcp_takes_real_messages_and_garbage_without_panicking() {
        for body in MCP_SEEDS {
            mcp_message(body.as_bytes());
        }
        mcp_message(b"{");
        mcp_message(&[0xFF, 0xFE]);
        mcp_message(b"[]");
        mcp_message(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":null}");
    }

    /// The JSON-RPC bodies the MCP transport tests send (initialize, the tool
    /// list and calls, a notification, a batch, malformed envelopes).
    pub(crate) const MCP_SEEDS: &[&str] = &[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"RETURN 1 AS n"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"write_cypher","arguments":{"statement":"CREATE (n)"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_schema","arguments":{}}}"#,
        r#"[{"jsonrpc":"2.0","id":6,"method":"ping"}]"#,
        r#"{"jsonrpc":"1.0","id":"x","method":7}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"RETURN 1 AS n","timeout_seconds":0}}}"#,
        r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"submit_feedback","arguments":{"expected":"a row","observed":"no row","category":"bug"}}}"#,
    ];
}
