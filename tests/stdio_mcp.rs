//! End-to-end MCP-surface proof for task `[057][M4]`.
//!
//! This test runs the *real* compiled `rust-docs-mcp` binary as a separate
//! process, connected over the operating-system stdio streams the `serve`
//! command is wired to, and drives the **assembled** MCP surface with raw
//! JSON-RPC 2.0 over a newline-delimited stream — no `rmcp` client. It is the
//! authoritative check for the task's two acceptance criteria:
//!
//! 1. **Discover and call all five tools, including pagination, invalid input,
//!    and empty results.** After the `initialize` handshake the test asks the
//!    server for `tools/list` and asserts all five documented tool names are
//!    advertised, then calls *each* of them:
//!    * `list_sources` — the eight canonical sources, the command-catalog keys,
//!      and the snapshot metadata;
//!    * `search_docs` — a valid query (ranked hits with citations), a paginated
//!      walk (a small `limit` followed by its `next_cursor` until the stream is
//!      exhausted, proving the pages concatenate losslessly), an *empty* result
//!      (zero hits with the "useful empty" `next_steps` guidance, not an
//!      error), and an *invalid* input (a blank query → `INVALID_PARAMS`);
//!    * `get_section` — a valid section id (its body, provenance, and citations)
//!      and a missing id (a typed not-found carrying the offending id in `data`);
//!    * `get_api_checklist` — a valid category filter and an *invalid* category
//!      (a typed error surfacing the discoverable categories);
//!    * `get_command_guidance` — a valid command key (its catalog entry plus the
//!      cited sections) and an *unsupported* key (a typed error surfacing the
//!      supported keys).
//! 2. **Read catalog / section resources and validate schemas, citations, and
//!    stdout protocol integrity.** The test reads the `rust-docs://catalog`
//!    resource (its JSON payload advertises the snapshot, the per-source status
//!    rows, the command entries, and the concrete resource URIs) and a section
//!    resource (`rust-docs://snapshots/<id>/sections/<id>`, whose JSON payload
//!    carries the section body and its provenance citations), plus an invalid
//!    section URI (a typed error). It also asserts **stdout protocol integrity**:
//!    *every* line the server writes to stdout is a JSON-RPC 2.0 message — no
//!    log, diagnostic, or panic text ever leaks onto the protocol stream.
//!
//! The client speaks raw JSON-RPC over a newline-delimited stream — no `rmcp`
//! client needed, so the check is hermetic and does not depend on the SDK's
//! internal task scheduler. `stderr` is redirected to a pipe and discarded, so
//! nothing the server logs can leak onto the protocol stream. `kill_on_drop(true)`
//! is the safety net that reaps the child even on a panic, but the assertions
//! prove a graceful self-exit on a clean client disconnect, not a forced kill.
//!
//! # Companion to [`stdio_lifecycle.rs`](stdio_lifecycle.rs)
//!
//! [`stdio_lifecycle.rs`](stdio_lifecycle.rs) owns the per-version negotiation
//! and the clean connect/disconnect proof for task `[005]`. This test owns the
//! M4 surface proof and, per the PR #77 review note, the *stricter* stdout
//! assertion: it drains the whole session and asserts **every** tail line is
//! JSON-RPC 2.0, not just up to the `initialize` reply. The two files are
//! complementary and both preserved.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::process::Command;

/// How long the test will wait for the server to answer a request and, after a
/// clean disconnect, to exit. A real stdio round-trip on localhost is
/// sub-second, but a full-corpus `search_docs` call inside a *debug* test binary
/// costs far more per round-trip than the server's own p95 — the client's
/// process-pipe I/O, serde, and debug-mode ranking dominate — so the pagination
/// walk below is *capped* (see `call_search_docs`) and this generous budget keeps
/// the suite comfortable under CI load while a larger corpus still cannot regress
/// the suite's wall-clock. A per-request deadline is derived from it below.
const BUDGET: Duration = Duration::from_secs(30);

/// The protocol version the test negotiates. `2025-11-25` is the highest
/// `initialize`-capable version the server negotiates to (a client that asks for
/// `2026-07-28` is down-negotiated to it, since that revision dropped the
/// `initialize` handshake), so it exercises the full `tools` + `resources`
/// surface the M4 work exposes.
const PROTOCOL_VERSION: &str = "2025-11-25";

/// The five documented tool names, in the order `all_tools` advertises them.
const TOOL_NAMES: [&str; 5] = [
    "list_sources",
    "search_docs",
    "get_section",
    "get_api_checklist",
    "get_command_guidance",
];

/// The active bundled snapshot's id — the seed corpus the `serve` binary always
/// loads at compile time.
const SNAPSHOT_ID: &str = "rust-docs-bundled-seed";

/// The canonical `rust-docs://catalog` resource identity.
const CATALOG_URI: &str = "rust-docs://catalog";

/// The eight canonical source collections, in registry order.
const SOURCES: [&str; 8] = [
    "api-guidelines",
    "style-guide",
    "cargo",
    "rustc",
    "rustup",
    "rustfmt",
    "clippy",
    "rustdoc",
];

/// A temporary per-test data directory, given to the child as `--data-dir` so
/// the process never writes the host's real application cache. `serve` does not
/// consult it (the bundled snapshot is loaded in-memory), but the flag keeps the
/// child's behaviour identical to the lifecycle test's hermetic posture.
fn fresh_data_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "rust-docs-mcp-stdio-mcp-{}-{}",
        std::process::id(),
        stamp,
    ))
}

/// A canonical section-resource URI for the given section id under the active
/// snapshot.
fn section_resource_uri(section_id: &str) -> String {
    format!("rust-docs://snapshots/{SNAPSHOT_ID}/sections/{section_id}")
}

// ---------------------------------------------------------------------------
// The driver: a tiny stateful raw-JSON-RPC client over the child's stdio.
// ---------------------------------------------------------------------------

/// A minimal JSON-RPC 2.0 client over a spawned `serve` process. It hands one
/// request at a time, reads stdout one newline-framed JSON-RPC message at a
/// time, and asserts — on *every* line it reads — that the line is a JSON-RPC
/// 2.0 message. That last assertion is the "stdout carries only protocol
/// traffic" half of AC2.
struct Client {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    reader: tokio::io::BufReader<tokio::process::ChildStdout>,
    next_id: u64,
    deadline: tokio::time::Instant,
    /// The raw stdout line of the most recent response frame, exactly as the
    /// server wrote it — including the trailing newline the codec appends.
    /// This is the number the 32 KiB frame cap actually bounds (issue #205):
    /// the re-serialized parsed response can differ from the wire by the
    /// newline, and a long or escape-dense request id inflates the frame in
    /// ways the parsed response hides.
    last_frame: Option<String>,
}

impl Client {
    /// Spawn the `serve` binary over piped stdio and complete the `initialize`
    /// handshake (request + `notifications/initialized`), the way a conforming
    /// MCP client does.
    async fn new() -> Self {
        Self::with_data_dir(&fresh_data_dir()).await
    }

    /// Spawn the `serve` binary over piped stdio against the given data
    /// directory, then complete the `initialize` handshake. Identical to
    /// [`Client::new`] except for the `--data-dir` target: a test can pre-place
    /// a corpus fixture under `<data_dir>/corpus/` before spawning, and the
    /// child's local-snapshot loader prefers that valid published snapshot over
    /// the embedded bundle (issue #201's wide-corpus fixtures).
    async fn with_data_dir(data_dir: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
            .arg("serve")
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Diagnostics are redirected to stderr and then discarded, so a log
            // the server emits can never leak onto the protocol stream.
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the test harness must be able to launch the `serve` binary");

        // Take the piped handles out *before* moving `child` into the struct, so
        // we never borrow a value we are about to move (E0382).
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");

        let mut client = Self {
            child,
            stdin,
            reader: tokio::io::BufReader::new(stdout),
            next_id: 0,
            deadline: tokio::time::Instant::now() + BUDGET,
            last_frame: None,
        };

        client.initialize().await;
        client.notify("notifications/initialized").await;
        client
    }

    /// Send the `initialize` request and assert the server echoes the negotiated
    /// protocol version and its implementation identity.
    async fn initialize(&mut self) {
        let response = self
            .request(
                "initialize",
                &json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "stdio-mcp-test", "version": "0.0.1" },
                }),
            )
            .await;
        assert_eq!(
            response.get("error"),
            None,
            "the initialization handshake must succeed, not error: {response}"
        );
        let result = response
            .get("result")
            .expect("`initialize` must return a result object");
        assert_eq!(
            result.get("protocolVersion").and_then(Value::as_str),
            Some(PROTOCOL_VERSION),
            "the server must echo the protocol version the client selected"
        );
        assert_eq!(
            result.pointer("/serverInfo/name").and_then(Value::as_str),
            Some(env!("CARGO_PKG_NAME")),
            "the handshake must carry the documented server identity"
        );
    }

    /// Send a JSON-RPC notification (no id, no response expected).
    async fn notify(&mut self, method: &str) {
        let message = json!({ "jsonrpc": "2.0", "method": method });
        let frame = serde_json::to_string(&message)
            .expect("encoding a hand-built JSON value must not fail");
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("writing a JSON-RPC notification to the child's stdin must not fail");
        self.stdin
            .flush()
            .await
            .expect("flushing the child's stdin must not fail");
    }

    /// Send a JSON-RPC request and return its response. The response's `id` is
    /// asserted to match the request's.
    async fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        // `exchange` owns the "write one frame, then read until the matching id"
        // loop, so a numbered request is just a delegated `exchange`.
        self.exchange(method, params, &json!(id)).await
    }

    /// Send a JSON-RPC request with an **explicitly supplied** request id — a
    /// number, a string, or any other JSON value — and return its response.
    /// The response's `id` is asserted to match the request's exactly, so a
    /// test can pin the correlation a long or escape-dense string id demands
    /// (issue #205).
    async fn request_with_id(&mut self, method: &str, params: &Value, id: &Value) -> Value {
        self.exchange(method, params, id).await
    }

    /// Call a tool by name with the given arguments object, returning the
    /// response.
    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            &json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Read a resource by URI, returning the response.
    async fn read_resource(&mut self, uri: &str) -> Value {
        self.request("resources/read", &json!({ "uri": uri })).await
    }

    /// Read a resource by URI with an explicitly supplied request id, returning
    /// the response.
    async fn read_resource_with_id(&mut self, uri: &str, id: &Value) -> Value {
        self.request_with_id("resources/read", &json!({ "uri": uri }), id)
            .await
    }
}

impl Client {
    /// Write one JSON-RPC message frame to the child's stdin and flush it.
    async fn write_frame(&mut self, message: &Value) {
        let frame =
            serde_json::to_string(message).expect("encoding a hand-built JSON value must not fail");
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("writing a JSON-RPC message to the child's stdin must not fail");
        self.stdin
            .flush()
            .await
            .expect("flushing the child's stdin must not fail");
    }

    /// Send one request and read the matching response, asserting every stdout
    /// line up to it is a JSON-RPC 2.0 message. Returns the response whose `id`
    /// matches the request. The raw wire line of the matching frame is recorded
    /// in [`Client::last_frame`], so a test can measure the exact bytes the
    /// 32 KiB cap bounds (issue #205).
    async fn exchange(&mut self, method: &str, params: &Value, id: &Value) -> Value {
        let message = json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "method": method,
            "params": params,
        });
        self.write_frame(&message).await;

        // Read lines until the one whose `id` matches. Every line must be a
        // JSON-RPC 2.0 message — the "stdout carries only protocol traffic"
        // assertion for this request.
        loop {
            let remaining = self
                .deadline
                .saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for the response to `{method}` (id {id:?})");
            }
            let mut line = String::new();
            match tokio::time::timeout(remaining, self.reader.read_line(&mut line)).await {
                Ok(Ok(0)) => panic!(
                    "the server closed stdout before answering `{method}` (id {id:?}) — \
                     a disconnected server"
                ),
                Ok(Ok(_)) => {}
                Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
                Err(_) => panic!("timed out waiting for the response to `{method}` (id {id:?})"),
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Every stdout line must be a JSON-RPC 2.0 message. This is the
            // concrete "stdout carries only protocol traffic" assertion (AC2).
            let value: Value =
                serde_json::from_str(trimmed).expect("every stdout line must be JSON");
            assert_eq!(
                value.get("jsonrpc").and_then(Value::as_str),
                Some("2.0"),
                "a non-JSON-RPC object leaked onto stdout: {trimmed}"
            );
            if value.get("id") == Some(id) {
                // Record the raw wire line — trailing newline included — before
                // moving it out: this is the frame's exact wire size.
                self.last_frame = Some(line);
                return value;
            }
        }
    }

    /// Send a request and assert the server closes stdout **without answering**
    /// — no result frame, no error frame, not even a partial line. This is the
    /// frame-floor transport refusal (issue #205): an oversized request id must
    /// never be serialized onto the wire, so the only compliant behavior is to
    /// shut the transport down instead of echoing the id into any frame.
    async fn request_expect_disconnect(&mut self, method: &str, params: &Value, id: &Value) {
        let message = json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "method": method,
            "params": params,
        });
        self.write_frame(&message).await;

        // The server must not answer: stdout closes with no frame at all. Any
        // line — a result, an error, or a fragment — would mean the oversized
        // id (or some reply to it) reached the wire.
        let mut line = String::new();
        match tokio::time::timeout(BUDGET, self.reader.read_line(&mut line)).await {
            Ok(Ok(0)) => {} // EOF with zero bytes: the refusal closed the transport.
            Ok(Ok(_)) => panic!(
                "the server answered the oversized-id request instead of refusing it \
                 transport-side: {line}"
            ),
            Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
            Err(_) => panic!(
                "timed out waiting for the server to close stdout after the \
                 oversized-id request — the refusal never reached the transport"
            ),
        }
    }

    /// Wait for the child to exit and assert a clean, successful exit. Used
    /// after [`Client::request_expect_disconnect`], where the server has
    /// already closed stdout and is winding down its session.
    async fn wait_clean_exit(&mut self) {
        match tokio::time::timeout(BUDGET, self.child.wait()).await {
            Ok(Ok(status)) => {
                assert!(
                    status.success(),
                    "after a frame-floor transport refusal the server must exit \
                     successfully, got {status:?}"
                );
            }
            Ok(Err(error)) => panic!("waiting on the child failed: {error}"),
            Err(_) => panic!("the child did not exit within {BUDGET:?} — a likely orphan"),
        }
    }

    /// The raw wire bytes of the most recent response frame, exactly as the
    /// server wrote them to stdout — trailing newline included. This is the
    /// number the [`MAX_RESPONSE_BYTES`] cap actually bounds (issue #205).
    fn last_frame_bytes(&self) -> usize {
        self.last_frame
            .as_ref()
            .expect("a response frame has been read since the last check")
            .len()
    }
}

// ---------------------------------------------------------------------------
// Test.
// ---------------------------------------------------------------------------

/// The authoritative M4 surface proof. Spawns the real `serve` binary, drives
/// the `initialize` handshake, then exercises AC1 (all five tools: pagination,
/// invalid input, empty results) and AC2 (catalog/section resources, schemas,
/// citations, stdout protocol integrity), and finally proves a clean self-exit
/// on a client disconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_exposes_the_five_tools_and_two_resources_over_stdio() {
    let mut client = Client::new().await;

    // ---- AC1: discover all five tools. ------------------------------------
    discover_all_five_tools(&mut client).await;

    // ---- AC1: call each tool (valid + invalid + empty + pagination). -------
    call_list_sources(&mut client).await;
    call_search_docs(&mut client).await;
    call_search_docs_query_binding(&mut client).await;
    call_get_section(&mut client).await;
    call_get_api_checklist(&mut client).await;
    call_get_command_guidance(&mut client).await;

    // ---- AC2: read the two resources (schemas, citations, integrity). -----
    read_catalog_resource(&mut client).await;
    read_section_resource(&mut client).await;

    // ---- AC2 (clean disconnect): close our stdin; the server self-exits. ---
    client.close_and_wait_clean().await;
}

// ---------------------------------------------------------------------------
// [P1][QA] #172 — resource discovery advertises *concrete, readable* section
// resources, paged. The bug: `list_resources` ignored its request and returned a
// fixed, unbound `rust-docs://section/{id}` template that no `resources/read`
// could satisfy, while the snapshot-bound, cap-bounded section discovery existed
// only inside the resource module. The fix wires the handler to the active
// snapshot's `section_resource_inventory`: the catalog leads the first (cursor-
// less) page, continuation pages carry section resources only, every advertised
// URI is the concrete canonical URI the server actually reads, and the request's
// continuation cursor is read + capped at the handler boundary (a foreign or
// malformed cursor is a typed `INVALID_PARAMS`, never a wrong page or a panic).
//
// This is a *separate* test with its own session budget so the large-corpus read
// sample below cannot regress the main surface test's wall-clock.
// ---------------------------------------------------------------------------

/// [P1][QA] #172: `resources/list` advertises concrete, readable section
/// resources, paged. The catalog leads the first page, continuation pages carry
/// section resources only, every advertised URI is snapshot-scoped and reads in
/// the same session, and a malformed/foreign cursor is a typed error. A capped
/// `search_docs` walk already proves the O(cap) discipline; this walk is read-
/// free except for a bounded sample of advertised section URIs, so the corpus
/// size cannot regress the suite.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resource_discovery_walks_to_exhaustion_and_reads_advertised_uris() {
    let mut client = Client::new().await;
    walk_resource_discovery_and_read_advertised_uris(&mut client).await;
    // A clean disconnect proves the discovery session leaves no orphan.
    client.close_and_wait_clean().await;
}

/// Walk `resources/list` to exhaustion (following `nextCursor`), assert the
/// discovery contract on every page, then read a bounded sample of the advertised
/// section URIs in the same session — including an anchored and a percent-
/// escaped-path section so the URI encoding is exercised — and reject a malformed
/// and a foreign discovery cursor.
///
/// The full "every advertised URI reads" enumeration is proven three ways that do
/// not bloat CI: the unit-level
/// `an_advertised_section_resource_uri_round_trips_to_a_read` maps the advertised
/// producer URI to a successful read; the unit-level
/// `section_resource_discovery_paginates_and_walks_every_section_uri` walks the
/// whole inventory and checks it equals the snapshot's section list exactly once;
/// and a release-mode raw-stdio probe reads every advertised URI end-to-end. This
/// protocol test keeps CI bounded by reading a *sample* of advertised section
/// URIs (the same O(cap) discipline the capped `search_docs` walk uses) while
/// still walking the *whole* read-free discovery stream.
async fn walk_resource_discovery_and_read_advertised_uris(client: &mut Client) {
    // --- Walk the discovery stream to exhaustion, following `nextCursor`. ----
    // Paging the inventory is read-free and cheap, so the list walk is not the
    // cost driver; a runaway (non-advancing) cursor is caught by the per-request
    // deadline in `exchange`, and the cap below bounds the walk's cost even if a
    // cursor ever stopped advancing.
    const WALK_PAGE_CAP: usize = 400;
    let mut cursor: Option<String> = None;
    let mut uris: Vec<String> = Vec::new();
    let mut pages = 0usize;
    loop {
        let params: Value = match &cursor {
            None => json!({}),
            Some(c) => json!({ "cursor": c }),
        };
        let response = client.request("resources/list", &params).await;
        assert_eq!(
            response.get("error"),
            None,
            "a discovery page must succeed: {response}"
        );
        // Bounded after JSON serialization: every frame the server sends fits the
        // 32 KiB cap.
        let frame = serde_json::to_vec(&response).expect("the response serialises");
        assert!(
            frame.len() <= MAX_RESPONSE_BYTES,
            "every discovery page is within the 32 KiB cap, got {} bytes",
            frame.len()
        );
        let resources = response["result"]["resources"]
            .as_array()
            .expect("`resources/list` returns a `resources` array");
        for resource in resources {
            let uri = resource["uri"]
                .as_str()
                .expect("a resource carries a `uri`");
            uris.push(uri.to_string());
        }
        pages += 1;
        assert!(
            pages <= WALK_PAGE_CAP,
            "the discovery must reach its final page within {WALK_PAGE_CAP} pages"
        );
        let next = response["result"].get("nextCursor").and_then(Value::as_str);
        match next {
            None => break, // the final page carries no continuation.
            Some(next_cursor) if pages == WALK_PAGE_CAP => {
                // Still advancing when the cap is hit: the stream is open and the
                // walk is bounded, not a runaway loop.
                assert!(!next_cursor.is_empty(), "a capped page still advances");
                break;
            }
            Some(next_cursor) => {
                cursor = Some(next_cursor.to_string());
            }
        }
    }

    // --- The discovery contract, asserted over the whole walked stream. ------
    assert!(!uris.is_empty(), "the discovery advertises resources");
    // No placeholders / templates: the obsolete `rust-docs://section/{id}` form
    // is gone; every advertised URI is a concrete, snapshot-scoped identity.
    for uri in &uris {
        assert!(
            !uri.contains('{') && !uri.contains('}'),
            "a placeholder/template URI leaked into discovery: {uri}"
        );
        assert!(
            !uri.starts_with("rust-docs://section/"),
            "the obsolete unbound section template leaked into discovery: {uri}"
        );
    }
    // The catalog resource leads the first page and appears exactly once.
    assert_eq!(
        uris.first().map(String::as_str),
        Some(CATALOG_URI),
        "the catalog resource leads the first page"
    );
    assert_eq!(
        uris.iter().filter(|u| u.as_str() == CATALOG_URI).count(),
        1,
        "the catalog resource is advertised exactly once"
    );
    // No duplicate URIs across the walk: the cursor advances past each page.
    let distinct: std::collections::BTreeSet<&str> = uris.iter().map(String::as_str).collect();
    assert_eq!(
        distinct.len(),
        uris.len(),
        "discovery carries no duplicate URIs across pages"
    );
    // Every non-catalog URI is snapshot-scoped under the active snapshot — the
    // fixed-snapshot contract (a URI naming another snapshot is never advertised).
    let section_prefix = format!("rust-docs://snapshots/{SNAPSHOT_ID}/sections/");
    for uri in &uris {
        if *uri != CATALOG_URI {
            assert!(
                uri.starts_with(&section_prefix),
                "every non-catalog discovery URI is snapshot-scoped under {section_prefix}: {uri}"
            );
        }
    }

    // --- Read a bounded sample of advertised section URIs in the same session.
    // The full enumeration is proven above; here the first and last advertised
    // section URIs, plus any carrying an anchor (`#`) or a percent-escaped chapter
    // path (`%`), are read so the anchor/escaped-path encoding is exercised and
    // each sampled advertised URI reads successfully (the discovery-to-read
    // round-trip the bug broke).
    let section_uris: Vec<&str> = uris
        .iter()
        .filter(|u| u.as_str() != CATALOG_URI)
        .map(String::as_str)
        .collect();
    assert!(
        !section_uris.is_empty(),
        "the discovery advertises at least one section resource"
    );
    // The seed corpus advertises both an anchored and an escaped-path section, so
    // the encoding paths are actually sampled rather than silently skipped.
    assert!(
        section_uris.iter().any(|u| u.contains('#')),
        "the seed corpus advertises at least one anchored section"
    );
    assert!(
        section_uris.iter().any(|u| u.contains('%')),
        "the seed corpus advertises at least one percent-escaped section path"
    );
    let mut to_read: Vec<&str> = Vec::new();
    to_read.push(section_uris[0]);
    to_read.push(*section_uris.last().expect("at least one section URI"));
    if let Some(anchor) = section_uris.iter().find(|u| u.contains('#')) {
        to_read.push(*anchor);
    }
    if let Some(escaped) = section_uris.iter().find(|u| u.contains('%')) {
        to_read.push(*escaped);
    }
    for uri in &to_read {
        let response = client.read_resource(uri).await;
        assert_eq!(
            response.get("error"),
            None,
            "an advertised section URI reads in the same session: {uri}: {response}"
        );
        let contents = response["result"]["contents"]
            .as_array()
            .expect("`contents` is an array");
        assert_eq!(
            contents[0]["uri"],
            json!(uri),
            "the read content carries the advertised URI"
        );
        assert_eq!(
            contents[0]["mimeType"],
            json!("application/json"),
            "a section resource is served as application/json"
        );
    }

    // --- A malformed discovery cursor is a typed `INVALID_PARAMS`. -----------
    let malformed = client
        .request("resources/list", &json!({ "cursor": "not-a-cursor" }))
        .await;
    assert_error(
        &malformed,
        -32602,
        "a malformed discovery cursor is a typed error",
    );

    // --- A foreign discovery cursor (minted for another operation) is a typed
    //     `INVALID_PARAMS`, not a wrong page. A `search_docs` cursor names the
    //     `Search` operation, so it must not resume section discovery.
    let search = client
        .call_tool("search_docs", json!({ "query": "Rust", "limit": 1 }))
        .await;
    if let Some(foreign) = search["result"]["structuredContent"]["next_cursor"].as_str() {
        let foreign_response = client
            .request("resources/list", &json!({ "cursor": foreign }))
            .await;
        assert_error(
            &foreign_response,
            -32602,
            "a foreign (search) cursor is rejected for section discovery",
        );
    } else {
        // A corpus with no pagination on this query would be degenerate; the
        // malformed-cursor assertion above already exercises the rejection path.
    }
}

// ---------------------------------------------------------------------------
// [P1][QA] #154 — error responses and user-controlled identifiers are bounded
// under the 32 KiB response cap. Over-cap inputs (section id, command, category,
// cursor, resource URI) are rejected at the handler boundary with a bounded
// `INVALID_PARAMS` error (a short diagnostic preview plus the original byte
// length), never the full input echoed in both the message and the `data`
// payload. A final serialized-size backstop guards the error path too, so no
// error response can exceed the cap. Success pagination and shell-operator
// rejection (exercised by the main test above) are unaffected.
// ---------------------------------------------------------------------------

/// The complete serialized response cap, in bytes: `32 * 1024`, the same bound
/// the successful-page path enforces ([`crate::pagination::MAX_RESPONSE_BYTES`]).
/// A newline-delimited JSON-RPC frame is the serialized object plus one newline,
/// so the object staying under this bound keeps the frame at or under the cap.
const MAX_RESPONSE_BYTES: usize = 32 * 1024;

/// The per-identifier cap the handler boundary enforces. Inputs at or under it
/// are not rejected by the cap; over it, a bounded `INVALID_PARAMS` is returned.
const MAX_IDENTIFIER_BYTES: usize = 4096;

/// Measure the complete serialized JSON-RPC frame a `response` represents: the
/// object re-serialized to its compact wire form (the frame the server writes is
/// this object plus a single trailing newline, so this is `frame - 1`).
fn serialized_frame_bytes(response: &Value) -> usize {
    serde_json::to_vec(response)
        .expect("a JSON-RPC response serializes to bytes")
        .len()
}

/// Assert a JSON-RPC error response is an error with the expected code **and**
/// that its complete serialized frame stays under the 32 KiB cap.
fn assert_bounded_error(response: &Value, expected_code: i32, context: &str) {
    assert_error(response, expected_code, context);
    let bytes = serialized_frame_bytes(response);
    assert!(
        bytes <= MAX_RESPONSE_BYTES,
        "{context}: the complete error frame must stay under the {MAX_RESPONSE_BYTES}-byte \
         response cap, but was {bytes} bytes: {response}"
    );
}

/// #154: the three reproduced over-cap inputs — a 40,000-character `section_id`,
/// `command`, and `category` — each produce a complete error frame that fits the
/// 32 KiB cap, over the real spawned stdio server. This is the exact
/// reproduction the issue reports (80 KB error responses bypassing the cap);
/// after the fix the responses are small `INVALID_PARAMS` errors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_cap_identifiers_produce_bounded_error_responses_over_stdio() {
    let mut client = Client::new().await;

    let big = "a".repeat(40_000);

    // 1. `get_section` / large `section_id`. Before the fix this echoed the
    //    full 40,000-char id into both the message and `data`, producing an
    //    ~80 KB error that bypassed the cap.
    let response = client
        .call_tool("get_section", json!({ "section_id": big.clone() }))
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 40,000-char section_id is a bounded INVALID_PARAMS",
    );
    assert_bounded_diagnostic(&response, "section_id", &big, "get_section");

    // 2. `get_command_guidance` / large `command`.
    let response = client
        .call_tool("get_command_guidance", json!({ "command": big.clone() }))
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 40,000-char command is a bounded INVALID_PARAMS",
    );
    assert_bounded_diagnostic(&response, "command", &big, "get_command_guidance");

    // 3. `get_api_checklist` / large `category`.
    let response = client
        .call_tool("get_api_checklist", json!({ "category": big.clone() }))
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 40,000-char category is a bounded INVALID_PARAMS",
    );
    assert_bounded_diagnostic(&response, "category", &big, "get_api_checklist");

    // The process is still alive and healthy: a subsequent valid call resolves.
    let response = client.call_tool("list_sources", json!({})).await;
    assert_eq!(
        response.get("error"),
        None,
        "the server stays alive after the over-cap calls: {response}"
    );

    client.close_and_wait_clean().await;
}

/// #154: overlong *multibyte* UTF-8 inputs are bounded by their UTF-8 byte
/// length (the quantity the cap measures), and the bounded preview never splits a
/// character across the cut — Unicode boundaries are safe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_cap_multibyte_utf8_inputs_are_bounded_over_stdio() {
    let mut client = Client::new().await;

    // 40,000 × "é" (a 3-byte character) = 120,000 bytes, far over the cap. The
    // byte-length cap rejects it, and the preview stays valid UTF-8.
    let big = "\u{e9}".repeat(40_000);
    assert!(
        big.len() > MAX_IDENTIFIER_BYTES,
        "the multibyte input exceeds the cap"
    );

    let response = client
        .call_tool("get_section", json!({ "section_id": big.clone() }))
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 120,000-byte multibyte section_id is a bounded INVALID_PARAMS",
    );
    // The diagnostic's byte count is the UTF-8 length (120,000), not the char
    // count (40,000) — the cap is measured in bytes.
    let data = &response["error"]["data"];
    assert_eq!(
        data["bytes"],
        json!(big.len()),
        "the diagnostic carries the UTF-8 byte length"
    );
    // The preview is bounded and valid UTF-8 (no split character).
    let preview = data["preview"]
        .as_str()
        .expect("the diagnostic carries a preview");
    assert!(
        preview.len() <= 64 + 3,
        "the preview is bounded, got {} bytes",
        preview.len()
    );
    assert!(
        std::str::from_utf8(preview.as_bytes()).is_ok(),
        "the preview is valid UTF-8"
    );

    client.close_and_wait_clean().await;
}

/// #154: every string-bearing input surface — a cursor, an unknown tool name, and
/// a section-resource URI — is bounded the same way, so a large value in any of
/// them cannot produce an over-cap error response.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_cap_cursors_tools_and_resource_uris_are_bounded_over_stdio() {
    let mut client = Client::new().await;
    let big = "a".repeat(40_000);

    // A large `cursor` on an otherwise valid tool is a bounded `INVALID_PARAMS`
    // (the cursor is capped before the cursor-decode error is reached).
    let response = client
        .call_tool(
            "get_section",
            json!({ "section_id": "api-guidelines/about#rust-api-guidelines", "cursor": big.clone() }),
        )
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 40,000-char cursor is a bounded INVALID_PARAMS",
    );

    // An unknown (and over-long) tool name is a bounded `METHOD_NOT_FOUND`: the
    // error's backstop truncates the echoed tool name so the frame fits.
    let response = client
        .request(
            "tools/call",
            &json!({ "name": big.clone(), "arguments": json!({}) }),
        )
        .await;
    assert_bounded_error(
        &response,
        -32601,
        "a 40,000-char unknown tool name is a bounded METHOD_NOT_FOUND",
    );

    // An over-long section-resource URI (a huge section id embedded in the URI) is
    // a bounded `INVALID_PARAMS`.
    let big_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/sections/{}", big);
    let response = client.read_resource(&big_uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "an over-long section-resource URI is a bounded INVALID_PARAMS",
    );

    client.close_and_wait_clean().await;
}

/// #154: the two `search_docs` string fields — `query` and `source` — are
/// bounded the same way. `search_docs` already caps a query at its own
/// 1000-byte limit (`QueryTooLarge`), but the handler-boundary cap
/// (`MAX_IDENTIFIER_BYTES`) fires first for a much larger input and returns a
/// bounded `INVALID_PARAMS` rather than the full echo; an over-long `source`
/// selector is bounded the same way. This exercises the remaining
/// string-bearing fields for AC3.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_cap_search_docs_query_and_source_are_bounded_over_stdio() {
    let mut client = Client::new().await;
    let big = "a".repeat(40_000);

    // A 40,000-char `query` is cap-rejected at the handler boundary (a bounded
    // `INVALID_PARAMS`), long before the search layer's own 1000-byte cap.
    let response = client
        .call_tool("search_docs", json!({ "query": big.clone() }))
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 40,000-char query is a bounded INVALID_PARAMS",
    );
    assert_bounded_diagnostic(&response, "query", &big, "search_docs/query");

    // An over-long optional `source` selector is bounded the same way.
    let response = client
        .call_tool(
            "search_docs",
            json!({ "query": "cargo build", "source": big.clone() }),
        )
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a 40,000-char source is a bounded INVALID_PARAMS",
    );
    assert_bounded_diagnostic(&response, "source", &big, "search_docs/source");

    client.close_and_wait_clean().await;
}

/// #154: the cap is a gate, not a rejection of everything large. Inputs at or
/// under the cap are not cap-rejected: a valid section id resolves, and an
/// invalid input exactly at the cap still reaches the not-found mapping (bounded
/// by the backstop) rather than the cap. A one-byte-over input is cap-rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn near_limit_valid_inputs_still_resolve_and_the_cap_gate_is_exact_over_stdio() {
    let mut client = Client::new().await;

    // A valid, short section id resolves — the cap does not interfere with
    // legitimate inputs.
    let response = client
        .call_tool(
            "get_section",
            json!({ "section_id": "api-guidelines/about#rust-api-guidelines" }),
        )
        .await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid section id resolves under the cap: {response}"
    );

    // An input exactly at the cap (4096 bytes) is *not* cap-rejected: it reaches
    // the not-found mapping. The response stays bounded (the backstop guards the
    // 4 KB echo).
    let at_cap = "x".repeat(MAX_IDENTIFIER_BYTES);
    let response = client
        .call_tool("get_section", json!({ "section_id": at_cap.clone() }))
        .await;
    assert_bounded_error(
        &response,
        -32002,
        "an at-cap invalid section_id is a bounded not-found (not a cap rejection)",
    );

    // One byte over the cap is cap-rejected (a bounded `INVALID_PARAMS`).
    let over_cap = "x".repeat(MAX_IDENTIFIER_BYTES + 1);
    let response = client
        .call_tool("get_section", json!({ "section_id": over_cap }))
        .await;
    assert_bounded_error(
        &response,
        -32602,
        "a one-byte-over-cap section_id is a bounded INVALID_PARAMS cap rejection",
    );

    client.close_and_wait_clean().await;
}

/// Assert a cap rejection's `data` payload carries the bounded diagnostic the
/// issue asks for: the field name, the original byte length, a short bounded
/// preview, and a `truncated` flag — **not** the full input echoed in the
/// message or `data`.
fn assert_bounded_diagnostic(response: &Value, field: &str, big_input: &str, tool: &str) {
    let data = &response["error"]["data"];
    assert_eq!(
        data.get("field"),
        Some(&json!(field)),
        "{tool}: the diagnostic names the offending field"
    );
    // The original length is carried so the caller knows how much was truncated.
    assert_eq!(
        data.get("bytes"),
        Some(&json!(big_input.len())),
        "{tool}: the diagnostic carries the original byte length"
    );
    assert_eq!(
        data.get("limit"),
        Some(&json!(MAX_IDENTIFIER_BYTES)),
        "{tool}: the diagnostic names the cap"
    );
    assert_eq!(
        data.get("truncated"),
        Some(&json!(true)),
        "{tool}: the diagnostic marks itself truncated"
    );
    // The preview is bounded (a short prefix + ellipsis), never the full input.
    let preview = data.get("preview").and_then(Value::as_str);
    assert!(
        preview.is_some_and(|p| p.len() <= 64 + 3),
        "{tool}: the preview is bounded, got {preview:?}"
    );
    // The full input is not echoed anywhere in the frame.
    let serialized = serde_json::to_string(response).expect("serialize the response");
    assert!(
        !serialized.contains("a".repeat(1000).as_str()),
        "{tool}: the full input must not be echoed in the error frame"
    );
}

// ---------------------------------------------------------------------------
// AC1 — discovery + each tool.
// ---------------------------------------------------------------------------

/// `tools/list` advertises exactly the five documented tools.
async fn discover_all_five_tools(client: &mut Client) {
    let response = client.request("tools/list", &json!({})).await;
    assert_eq!(
        response.get("error"),
        None,
        "tools/list must succeed: {response}"
    );
    let tools = response["result"]["tools"]
        .as_array()
        .expect("`tools/list` returns a `tools` array");
    let advertised: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for name in TOOL_NAMES {
        assert!(
            advertised.contains(&name),
            "`tools/list` must advertise `{name}`; advertised: {advertised:?}"
        );
    }
    // Exactly five tools — no more, no fewer.
    assert_eq!(
        advertised.len(),
        TOOL_NAMES.len(),
        "`tools/list` advertises exactly the five tools, got: {advertised:?}"
    );
    // Each advertised tool carries a JSON-schema input object and a description.
    for tool in tools {
        assert!(
            tool.get("description").and_then(Value::as_str).is_some(),
            "every tool carries a description: {tool}"
        );
        assert!(
            tool.get("inputSchema").is_some(),
            "every tool carries an input schema: {tool}"
        );
    }
}

/// `list_sources` returns the eight sources, the command-catalog keys, and the
/// snapshot metadata.
async fn call_list_sources(client: &mut Client) {
    let response = client.call_tool("list_sources", json!({})).await;
    assert_eq!(
        response.get("error"),
        None,
        "list_sources must succeed: {response}"
    );
    let structured = &response["result"]["structuredContent"];
    assert_eq!(
        structured["snapshot_id"], SNAPSHOT_ID,
        "the response names the active snapshot"
    );
    let sources = structured["sources"].as_array().expect("a `sources` array");
    assert_eq!(
        sources.len(),
        SOURCES.len(),
        "all eight canonical sources are listed"
    );
    let ids: Vec<&str> = sources.iter().filter_map(|s| s["id"].as_str()).collect();
    for expected in SOURCES {
        assert!(
            ids.contains(&expected),
            "list_sources must name the `{expected}` source; got {ids:?}"
        );
    }
    // The command-catalog keys are surfaced for `get_command_guidance`
    // discovery.
    let commands = structured["commands"]
        .as_array()
        .expect("a `commands` array");
    assert!(
        !commands.is_empty(),
        "the command catalog is surfaced for discovery"
    );
    // The schema version is echoed.
    assert!(
        structured.get("schema_version").is_some(),
        "the response carries the schema version"
    );
}

/// `search_docs`: a valid query yields ranked, cited hits; a paginated walk
/// concatenates losslessly; an empty query yields useful-empty guidance (not an
/// error); a blank query is a typed `INVALID_PARAMS`.
async fn call_search_docs(client: &mut Client) {
    // --- A valid query: ranked hits with citations. --------------------------
    let response = client
        .call_tool("search_docs", json!({ "query": "C-CONV" }))
        .await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid search must succeed: {response}"
    );
    let structured = &response["result"]["structuredContent"];
    assert_eq!(structured["snapshot_id"], SNAPSHOT_ID);
    let hits = structured["hits"]
        .as_array()
        .expect("a valid search returns hits");
    assert!(
        !hits.is_empty(),
        "the query `C-CONV` matches a section in the seed corpus"
    );
    for hit in hits {
        assert!(
            hit.get("section_id").and_then(Value::as_str).is_some(),
            "every hit names a section id: {hit}"
        );
        assert!(
            hit.get("source").and_then(Value::as_str).is_some(),
            "every hit names its source: {hit}"
        );
        assert!(
            hit.get("excerpt").and_then(Value::as_str).is_some(),
            "every hit carries an excerpt: {hit}"
        );
        // Citations back the hit (a non-empty, schema-conformant array).
        let citations = hit.get("citations").and_then(Value::as_array);
        assert!(citations.is_some(), "every hit carries citations: {hit}");
        for citation in citations.unwrap() {
            assert!(
                citation.get("source").and_then(Value::as_str).is_some(),
                "every citation names its source: {citation}"
            );
        }
    }

    // --- Pagination: a small limit paginates; walking it concatenates. -------
    // A `limit` of one over the real corpus (#170 grew it to 877 sections) now
    // matches the bulk of the corpus, so an *unbounded* "walk until exhausted"
    // loop would perform one JSON-RPC round-trip per distinct match — hundreds of
    // them — and blow the test's time budget on slow/CI machines (the F-1
    // regression: the 545 -> 877 corpus growth pushed a limit-one walk past the
    // 15 s `BUDGET` on CI/MSRV). The pagination *contract* — each page is a
    // complete page, the cursor advances without duplicate section ids, and the
    // concatenation is lossless — is proven by walking a *bounded* number of
    // pages: every page we read is read losslessly, and a non-advancing (runaway)
    // cursor would still push `pages` past the distinct count and trip the
    // assertion below; the per-request deadline in `exchange` is the fast-fail net
    // for a true runaway loop. Capping the walk makes its cost O(cap) rather than
    // O(distinct matches), so a larger corpus cannot regress the test again. The
    // cap (48 pages) is a strong multi-page lossless proof and keeps the suite
    // fast; the larger budget (30 s, see `BUDGET`) absorbs CI hardware variance
    // on top of that bound.
    const WALK_PAGE_CAP: usize = 48;
    let mut cursor: Option<String> = None;
    let mut collected: Vec<String> = Vec::new();
    let mut pages = 0usize;
    loop {
        let mut args = json!({ "query": "Rust", "limit": 1 });
        if let Some(c) = cursor.take() {
            args["cursor"] = json!(c);
        }
        let response = client.call_tool("search_docs", args).await;
        assert_eq!(
            response.get("error"),
            None,
            "a paginated search must succeed: {response}"
        );
        let structured = &response["result"]["structuredContent"];
        for hit in structured["hits"].as_array().expect("a hits array") {
            collected.push(
                hit["section_id"]
                    .as_str()
                    .expect("a section id")
                    .to_string(),
            );
        }
        pages += 1;
        if structured.get("truncated").and_then(Value::as_bool) != Some(true) {
            // The stream is exhausted: the final page carries no next cursor.
            assert!(
                structured.get("next_cursor").is_none()
                    || structured.get("next_cursor") == Some(&Value::Null),
                "the final page carries no next cursor: {structured}"
            );
            break;
        }
        // A truncated page carries a non-empty next cursor that advances to the
        // next unread page.
        let next_cursor = structured
            .get("next_cursor")
            .and_then(Value::as_str)
            .expect("a truncated page carries a next cursor")
            .to_string();
        // Bound the walk so a large corpus cannot exceed the time budget: stop
        // after `WALK_PAGE_CAP` pages even while the stream is still open. The
        // non-empty cursor we stop on proves the walk continued losslessly past
        // the cap; a small corpus instead exhausts here and asserts no cursor.
        if pages == WALK_PAGE_CAP {
            assert!(
                !next_cursor.is_empty(),
                "the page that hits the walk cap still carries a next cursor"
            );
            break;
        }
        cursor = Some(next_cursor);
    }
    assert!(
        !collected.is_empty(),
        "the paginated search returns at least one hit"
    );
    assert!(
        pages > 1,
        "a limit of one over the seed corpus spans more than one page"
    );
    // The concatenated pages contain no duplicate section ids (the cursor
    // advances past the page just returned).
    let distinct: std::collections::BTreeSet<&str> = collected.iter().map(String::as_str).collect();
    assert_eq!(
        distinct.len(),
        collected.len(),
        "concatenated pages carry no duplicate hits: {collected:?}"
    );
    // Bounded, non-truncating pagination, corpus-derived: a limit-one walk
    // returns exactly one new distinct section per page, so the number of pages
    // can never exceed the number of distinct matches. The hand-authored
    // 8-section corpus is gone, replaced by the real upstream corpus (#150, the
    // routine command families plus the full books; #170 grew it to 877
    // sections), so `Rust` matches the bulk of the corpus. Capping the walk at
    // `WALK_PAGE_CAP` keeps this assertion fast and corpus-growth-proof while
    // still proving the per-page lossless-concatenation contract over a real,
    // large corpus: a non-advancing (runaway) cursor would push `pages` past the
    // distinct count and break this; the per-request deadline in `exchange` is the
    // fast-fail net for a true runaway loop.
    assert!(
        pages <= distinct.len(),
        "a limit-one walk is bounded by its distinct matches: {pages} pages over \
         {} distinct matches",
        distinct.len(),
    );

    // --- Empty result: zero hits with useful-empty guidance, not an error. ---
    let response = client
        .call_tool(
            "search_docs",
            json!({ "query": "zzzzz_no_such_token_qwerty" }),
        )
        .await;
    assert_eq!(
        response.get("error"),
        None,
        "an empty search is a result, not an error: {response}"
    );
    let structured = &response["result"]["structuredContent"];
    // Zero hits: `hits` is either absent (skip-if-empty) or an empty array.
    let empty = match structured.get("hits") {
        None => true,
        Some(Value::Array(arr)) => arr.is_empty(),
        _ => false,
    };
    assert!(
        empty,
        "a non-matching query returns zero hits: {structured}"
    );
    // The useful-empty guidance is offered.
    let next_steps = structured["next_steps"].as_array();
    assert!(
        next_steps.map(|a| !a.is_empty()).unwrap_or(false),
        "a zero-hit search offers useful-empty next steps: {structured}"
    );

    // --- Invalid input: a blank query is a typed INVALID_PARAMS (-32602). ----
    let response = client
        .call_tool("search_docs", json!({ "query": "   " }))
        .await;
    assert_error(&response, -32602, "a blank search query is INVALID_PARAMS");
}

/// #[171] `search_docs` binds its pagination cursor to the exact query (AC1–AC4
/// through the spawned `serve` binary over real stdio). A cursor minted for one
/// query cannot be replayed after the query changes — a bounded `INVALID_PARAMS`
/// that does not echo the query text — while an identical query resumes the same
/// stream losslessly. This is the seam a client most often trips: it re-sends a
/// stale cursor after a prompt edit.
async fn call_search_docs_query_binding(client: &mut Client) {
    // --- Mint a cursor from a query that truncates. -------------------------
    let first = client
        .call_tool("search_docs", json!({ "query": "Rust", "limit": 1 }))
        .await;
    assert_eq!(
        first.get("error"),
        None,
        "a valid `search_docs` call must succeed, not error: {first}"
    );
    let first = &first["result"]["structuredContent"];
    assert_eq!(
        first.get("truncated").and_then(Value::as_bool),
        Some(true),
        "a limit-one `Rust` search truncates and carries a cursor: {first}"
    );
    let cursor = first
        .get("next_cursor")
        .and_then(Value::as_str)
        .expect("a truncated page carries a next cursor")
        .to_string();
    let first_hit = first["hits"][0]["section_id"]
        .as_str()
        .expect("the first page returns a hit")
        .to_string();

    // --- AC1: a changed query with the old cursor is a bounded INVALID_PARAMS.
    //
    // The new query is the highest-ranked result of its *own* call, so absent
    // the binding the cursor would silently skip it. With the binding, the
    // resume is rejected before ranking, not silently advanced.
    let mismatched = client
        .call_tool(
            "search_docs",
            json!({ "query": "cargo", "limit": 1, "cursor": cursor.clone() }),
        )
        .await;
    assert_error(
        &mismatched,
        -32602,
        "a changed query with an old cursor is INVALID_PARAMS",
    );

    // --- AC1: the error output never echoes the query text. ----------------
    //
    // `MismatchField::Query` reports through fixed labels ("the current query",
    // "the query the cursor was bound to"); the mismatched query must not leak
    // into the error's message or structured data.
    let error = &mismatched["error"];
    let error_text = serde_json::to_string(error).expect("serializing an error must not fail");
    assert!(
        !error_text.contains("Rust") && !error_text.contains("cargo"),
        "the query-mismatch error must not echo either query text: {error_text}"
    );
    assert_eq!(
        error
            .get("data")
            .and_then(|d| d.get("field"))
            .and_then(Value::as_str),
        Some("query"),
        "the mismatch is attributed to the query field: {error}"
    );

    // --- AC2: an identical query resumes the same stream losslessly. -------
    let resumed = client
        .call_tool(
            "search_docs",
            json!({ "query": "Rust", "limit": 1, "cursor": cursor }),
        )
        .await;
    assert_eq!(
        resumed.get("error"),
        None,
        "an identical-query resume must succeed, not error: {resumed}"
    );
    let resumed = &resumed["result"]["structuredContent"];
    let resumed_hit = resumed["hits"][0]["section_id"]
        .as_str()
        .expect("the resumed page returns a hit")
        .to_string();
    assert_ne!(
        resumed_hit, first_hit,
        "the resumed page advances past the first hit"
    );
    assert_eq!(
        resumed.get("snapshot_id").and_then(Value::as_str),
        first.get("snapshot_id").and_then(Value::as_str),
        "both pages are read from the same snapshot"
    );
}

// ---------------------------------------------------------------------------
// [P2][QA] #173 — the retrieval-quality ranking proof, driven through the *real*
// spawned `serve` binary over genuine OS stdio (the seam the issue exercises,
// not the index unit test). Two behaviours the fix must hold end-to-end:
//
//   * **Primary-first (C-CONV).** `search_docs({"query":"C-CONV"})` must rank
//     the *primary* guideline explanation — the section whose own heading carries
//     the `(C-CONV)` marker — ahead of the standard-library section that merely
//     *inherits* the same code. Before the fix the inherited
//     `more-examples-from-the-standard-library` section won on raw BM25; the
//     `primary_code` sort key now lifts the primary rule first.
//   * **Cross-source NL ranking + preserved bounds/citations.** A couple of the
//     natural-language queries the issue reported as misses (E-009 imports, E-044
//     rustdoc options) now surface their expected source in the top five, and
//     every response stays within the server's response bound with its citations
//     intact — the ranking change must not trade the C-CONV order for a broken
//     or unbounded response.
//
// This is a *separate* test with its own session budget so the per-query ranked
// walks cannot regress the main surface test's wall-clock.
// ---------------------------------------------------------------------------

/// The primary C-CONV explanation: the `api-guidelines/naming` section whose own
/// heading carries the `(C-CONV)` marker.
const CCONV_PRIMARY: &str =
    "api-guidelines/naming#ad-hoc-conversions-follow-as_-to_-into_-conventions-c-conv";

/// The inherited secondary section that used to outrank the primary C-CONV rule
/// on raw BM25; the fix must demote it below `CCONV_PRIMARY`.
const CCONV_INHERITED: &str = "api-guidelines/naming#more-examples-from-the-standard-library";

/// Assert a `search_docs` response is a successful, *bounded* result whose hits
/// each carry the fields the response contract promises: a source, a non-empty
/// excerpt, and a non-empty, source-attributed citations array. The whole
/// response frame must stay under the 32 KiB response cap — the "preserve
/// response bounds" half of the issue, so the ranking change never trades order
/// for an oversized or citation-less response.
fn assert_bounded_ranked<'a>(response: &'a Value, context: &str) -> Vec<&'a Value> {
    assert_eq!(
        response.get("error"),
        None,
        "the ranked search must succeed: {response}"
    );
    let structured = &response["result"]["structuredContent"];
    // The complete serialized frame must stay under the response cap.
    let bytes = serialized_frame_bytes(response);
    assert!(
        bytes <= MAX_RESPONSE_BYTES,
        "{context}: the complete response frame must stay under the \
         {MAX_RESPONSE_BYTES}-byte response cap, but was {bytes} bytes: {response}"
    );
    let hits = structured["hits"]
        .as_array()
        .expect("a ranked search returns a hits array");
    assert!(
        !hits.is_empty(),
        "{context}: the query must match a section"
    );
    for hit in hits {
        assert!(
            hit.get("section_id").and_then(Value::as_str).is_some(),
            "every hit names a section id: {hit}"
        );
        assert!(
            hit.get("source").and_then(Value::as_str).is_some(),
            "every hit names its source: {hit}"
        );
        assert!(
            hit.get("excerpt")
                .and_then(Value::as_str)
                .is_some_and(|e| !e.is_empty()),
            "every hit carries a non-empty excerpt: {hit}"
        );
        // Citations back the hit: a non-empty, source-attributed array.
        let citations = hit.get("citations").and_then(Value::as_array);
        let citations = citations.expect("every hit carries a citations array: {hit}");
        assert!(!citations.is_empty(), "every hit carries citations: {hit}");
        for citation in citations {
            assert!(
                citation.get("source").and_then(Value::as_str).is_some(),
                "every citation names its source: {citation}"
            );
        }
    }
    hits.iter().collect()
}

/// #173: the real `serve` binary ranks the primary C-CONV explanation first (not
/// the inherited example list) and keeps the reported NL queries both surfaced
/// and response-bounded with citations intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_docs_ranks_primary_guideline_first_over_inherited_sections() {
    let mut client = Client::new().await;

    // --- AC2: C-CONV ranks the primary rule first. -------------------------
    // The exact reproduction the issue reports. No `limit` (the default five) so
    // the response is the server's natural ranking, not a page slice.
    let response = client
        .call_tool("search_docs", json!({ "query": "C-CONV" }))
        .await;
    let hits = assert_bounded_ranked(&response, "the C-CONV ranking");
    let top1 = hits[0]["section_id"]
        .as_str()
        .expect("the top hit names a section id");
    assert_eq!(
        top1, CCONV_PRIMARY,
        "`C-CONV` must rank the primary guideline explanation first, not the \
         inherited example section: {response}"
    );
    // The inherited secondary section must no longer lead; if it is present it is
    // ranked *after* the primary rule, not ahead of it.
    let inherited_positions: Vec<usize> = hits
        .iter()
        .enumerate()
        .filter(|(_, h)| h["section_id"] == CCONV_INHERITED)
        .map(|(i, _)| i)
        .collect();
    for &pos in &inherited_positions {
        assert!(
            pos > 0,
            "the inherited section must be demoted below the primary rule: {response}"
        );
    }

    // --- AC2: two previously-missing NL queries surface their source. -------
    // Each was in the issue's miss list; the ranking change must now surface its
    // expected source in the top five, with the response still bounded and cited.
    for (query, expected_source, context) in [
        (
            "how should use imports be organized and grouped?",
            "style-guide",
            "E-009 imports",
        ),
        (
            "what rustdoc configuration options exist?",
            "rustdoc",
            "E-044 rustdoc options",
        ),
    ] {
        let response = client
            .call_tool("search_docs", json!({ "query": query, "limit": 5 }))
            .await;
        let hits = assert_bounded_ranked(&response, context);
        // The ranking change must keep the result within the requested bound.
        assert!(
            hits.len() <= 5,
            "{context}: the limit-5 request must return at most five hits, got {}",
            hits.len()
        );
        let surfaced = hits.iter().any(|h| h["source"] == expected_source);
        assert!(
            surfaced,
            "{context}: the query must surface its expected source `{expected_source}` in the top five: {response}"
        );
    }

    // --- AC2: a clean disconnect proves the session leaves no orphan. -------
    client.close_and_wait_clean().await;
}

/// `get_section`: a valid section id yields its body + provenance + citations; a
/// missing id is a typed not-found carrying the offending id.
async fn call_get_section(client: &mut Client) {
    // --- A valid section id. ------------------------------------------------
    let response = client
        .call_tool(
            "get_section",
            json!({ "section_id": "api-guidelines/about#rust-api-guidelines" }),
        )
        .await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid section must resolve: {response}"
    );
    let section = &response["result"]["structuredContent"]["section"];
    assert_eq!(section["id"], "api-guidelines/about#rust-api-guidelines");
    assert_eq!(section["source"], "api-guidelines");
    // The body is served verbatim (non-empty).
    assert!(
        section["body"].as_str().is_some_and(|b| !b.is_empty()),
        "the section body is served"
    );
    // Provenance: the canonical URL and a freshness verdict are present.
    assert!(
        section.get("canonical_url").is_some(),
        "the section carries its canonical URL"
    );
    assert!(
        matches!(
            section["freshness"].as_str(),
            Some("fresh" | "stale" | "unknown")
        ),
        "the section carries a freshness verdict: {section}"
    );
    // Citations back the section.
    let citations = section.get("citations").and_then(Value::as_array);
    assert!(
        citations.is_some(),
        "the section carries citations: {section}"
    );
    // The schema version is echoed.
    assert!(
        response["result"]["structuredContent"]
            .get("schema_version")
            .is_some(),
        "the response carries the schema version"
    );

    // --- A missing section id is a typed not-found. -------------------------
    let response = client
        .call_tool(
            "get_section",
            json!({ "section_id": "cargo/does-not-exist" }),
        )
        .await;
    assert_error(
        &response,
        -32002,
        "a missing section is a typed not-found (-32002)",
    );
    // The offending id is surfaced in the error `data` for self-correction.
    assert_eq!(
        response["error"]["data"]["section_id"],
        json!("cargo/does-not-exist"),
        "the not-found error surfaces the offending section id"
    );
}

/// `get_api_checklist`: a valid category filters; an invalid category is a typed
/// error surfacing the discoverable categories.
async fn call_get_api_checklist(client: &mut Client) {
    // --- A valid category filter. -------------------------------------------
    let response = client
        .call_tool("get_api_checklist", json!({ "category": "Naming" }))
        .await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid category resolves: {response}"
    );
    let structured = &response["result"]["structuredContent"];
    assert_eq!(
        structured["category"],
        json!("Naming"),
        "the response echoes the requested category"
    );
    let entries = structured["entries"]
        .as_array()
        .expect("an `entries` array");
    assert!(
        !entries.is_empty(),
        "the `Naming` category has entries in the seed corpus"
    );
    for entry in entries {
        assert!(
            entry.get("code").and_then(Value::as_str).is_some(),
            "every entry carries an upstream code: {entry}"
        );
        assert_eq!(
            entry["category"],
            json!("Naming"),
            "a filtered entry belongs to the requested category"
        );
    }

    // --- An invalid category is a typed error with discoverable categories. --
    let response = client
        .call_tool(
            "get_api_checklist",
            json!({ "category": "No Such Category" }),
        )
        .await;
    assert_error(
        &response,
        -32002,
        "an unknown category is a typed not-found (-32002)",
    );
    let data = &response["error"]["data"];
    assert_eq!(
        data["category"],
        json!("No Such Category"),
        "the error surfaces the requested category"
    );
    let categories = data.get("categories").and_then(Value::as_array);
    assert!(
        categories.is_some_and(|c| !c.is_empty()),
        "the error surfaces the discoverable categories: {data}"
    );
}

/// `get_command_guidance`: a valid command key yields its entry + cited sections;
/// an unsupported key is a typed error surfacing the supported keys.
async fn call_get_command_guidance(client: &mut Client) {
    // --- A valid command key. -----------------------------------------------
    let response = client
        .call_tool("get_command_guidance", json!({ "command": "cargo build" }))
        .await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid command key resolves: {response}"
    );
    let structured = &response["result"]["structuredContent"];
    assert_eq!(structured["entry"]["key"], json!("cargo build"));
    assert!(
        structured["entry"]["purpose"]
            .as_str()
            .is_some_and(|p| !p.is_empty()),
        "the entry carries a purpose"
    );
    // The cited section bodies are resolved into the `sections` page.
    let sections = structured["sections"]
        .as_array()
        .expect("a `sections` array");
    assert!(
        !sections.is_empty(),
        "`cargo build` cites at least one upstream section in the seed corpus"
    );
    for section in sections {
        assert!(
            section.get("id").and_then(Value::as_str).is_some(),
            "every cited section carries an id: {section}"
        );
        // Each cited section is served with its provenance.
        assert!(
            section.get("source").and_then(Value::as_str).is_some(),
            "every cited section carries its source: {section}"
        );
    }

    // --- The other routine command families also resolve on the seed. -------
    // Since issue [#149] unified the catalog with the snapshot, the seed's
    // catalog is derived from its own sections, so every seed-advertised key
    // resolves rather than dangling into a `-32603` (`UnresolvedSection`). This
    // is the AC3 "routine command families work on a fresh offline launch"
    // property, driven through the stdio seam.
    for key in ["cargo test", "rustup show"] {
        let response = client
            .call_tool("get_command_guidance", json!({ "command": key }))
            .await;
        assert_eq!(
            response.get("error"),
            None,
            "the routine command `{key}` resolves on the seed: {response}"
        );
        let structured = &response["result"]["structuredContent"];
        assert_eq!(
            structured["entry"]["key"],
            json!(key),
            "`{key}` round-trips its command key"
        );
        let sections = structured["sections"]
            .as_array()
            .expect("a `sections` array");
        assert!(
            !sections.is_empty(),
            "`{key}` cites at least one upstream section in the seed corpus"
        );
    }

    // --- An unsupported key is a typed error with the supported keys. -------
    let response = client
        .call_tool(
            "get_command_guidance",
            json!({ "command": "cargo frobnicate" }),
        )
        .await;
    assert_error(
        &response,
        -32002,
        "an unsupported command key is a typed not-found (-32002)",
    );
    let data = &response["error"]["data"];
    assert_eq!(
        data["requested"],
        json!("cargo frobnicate"),
        "the error surfaces the requested key"
    );
    let supported = data.get("supported").and_then(Value::as_array);
    assert!(
        supported.is_some_and(|s| !s.is_empty()),
        "the error surfaces the supported command keys: {data}"
    );
}

// ---------------------------------------------------------------------------
// AC2 — resources.
// ---------------------------------------------------------------------------

/// `resources/list` advertises the catalog and the section resource.
async fn read_catalog_resource(client: &mut Client) {
    // The discovery listing.
    let list = client.request("resources/list", &json!({})).await;
    assert_eq!(
        list.get("error"),
        None,
        "resources/list must succeed: {list}"
    );
    let resources = list["result"]["resources"]
        .as_array()
        .expect("`resources/list` returns a `resources` array");
    let uris: Vec<&str> = resources.iter().filter_map(|r| r["uri"].as_str()).collect();
    assert!(
        uris.contains(&CATALOG_URI),
        "`resources/list` must advertise `{CATALOG_URI}`; advertised: {uris:?}"
    );

    // Read the catalog resource and validate its JSON payload.
    let response = client.read_resource(CATALOG_URI).await;
    assert_eq!(
        response.get("error"),
        None,
        "reading the catalog resource must succeed: {response}"
    );
    let contents = &response["result"]["contents"];
    let contents = contents.as_array().expect("`contents` is an array");
    assert_eq!(
        contents[0]["uri"],
        json!(CATALOG_URI),
        "the resource content carries the catalog URI"
    );
    assert_eq!(
        contents[0]["mimeType"],
        json!("application/json"),
        "the catalog resource is served as application/json"
    );
    // The text payload is itself a JSON object (schema conformance by round-trip).
    let text = contents[0]["text"].as_str().expect("a JSON text payload");
    let payload: Value =
        serde_json::from_str(text).expect("the catalog resource text is a JSON object");
    assert!(
        payload.is_object(),
        "the catalog resource payload is a JSON object"
    );
    assert_eq!(
        payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the catalog names the active snapshot"
    );
    // The per-source status rows are present (one per canonical source).
    let sources = payload.get("sources").and_then(Value::as_array);
    assert!(
        sources.is_some_and(|s| s.len() == SOURCES.len()),
        "the catalog advertises all eight source status rows"
    );
    // The command entries and the concrete resource URIs are advertised.
    let commands = payload.get("commands").and_then(Value::as_array);
    assert!(
        commands.is_some(),
        "the catalog advertises its command entries"
    );
    let resource_uris = payload.get("resource_uris").and_then(Value::as_array);
    assert!(
        resource_uris.is_some_and(|r| !r.is_empty()),
        "the catalog advertises its concrete resource URIs"
    );
}

/// A section resource: its JSON payload carries the section body + provenance
/// citations; an invalid section URI is a typed error.
async fn read_section_resource(client: &mut Client) {
    let uri = section_resource_uri("api-guidelines/about#rust-api-guidelines");
    let response = client.read_resource(&uri).await;
    assert_eq!(
        response.get("error"),
        None,
        "a section resource reads: {response}"
    );
    let contents = response["result"]["contents"]
        .as_array()
        .expect("`contents` is an array");
    assert_eq!(
        contents[0]["uri"],
        json!(uri),
        "the resource content carries the section URI"
    );
    assert_eq!(
        contents[0]["mimeType"],
        json!("application/json"),
        "the section resource is served as application/json"
    );
    let text = contents[0]["text"].as_str().expect("a JSON text payload");
    let payload: Value =
        serde_json::from_str(text).expect("the section resource text is a JSON object");
    let section = &payload["section"];
    assert_eq!(
        section["id"],
        json!("api-guidelines/about#rust-api-guidelines"),
        "the section resource carries its section"
    );
    assert!(
        section
            .get("body")
            .and_then(Value::as_str)
            .is_some_and(|b| !b.is_empty()),
        "the section resource serves the body"
    );
    // Provenance: citations and the canonical URL are present.
    assert!(
        section.get("citations").is_some(),
        "the section resource carries citations"
    );
    assert!(
        section.get("canonical_url").is_some(),
        "the section resource carries its canonical URL"
    );

    // --- An invalid section URI is a typed error. ---------------------------
    let bad = section_resource_uri("cargo/does-not-exist");
    let response = client.read_resource(&bad).await;
    assert_error(
        &response,
        -32002,
        "an absent section resource is a typed not-found (-32002)",
    );
}

// ---------------------------------------------------------------------------
// Shared helpers.
// ---------------------------------------------------------------------------

impl Client {
    /// Close our side of the child's stdin (an EOF the stdio transport treats as
    /// the end of the session), **drain whatever the server still has on
    /// stdout**, assert every remaining line is a JSON-RPC 2.0 message, and
    /// assert the server self-exits cleanly within the budget. The first and
    /// last are the "no orphaned process" claim; the drain is the *stricter*
    /// AC2 check that asserts the tail of the session — not just the lines up to
    /// the final response.
    async fn close_and_wait_clean(mut self) {
        // Dropping the piped stdin writer closes its write end, which the stdio
        // transport reads as an EOF — the end of the session. This mirrors the
        // lifecycle test's `drop(stdin)`.
        drop(self.stdin);

        // Now drain the child's remaining stdout. After the final response the
        // server may still emit a trailing notification, a misrouted log line,
        // or a panic message; EOF (the server closing stdout as it exits) ends
        // the drain. Every line it writes must be a JSON-RPC 2.0 message — the
        // "stdout carries only protocol traffic" assertion for the *tail* of the
        // session, the stricter check PR #77 asked for. Each read gets a fresh
        // budget so a slow session cannot make the drain time out spuriously.
        loop {
            let mut line = String::new();
            match tokio::time::timeout(BUDGET, self.reader.read_line(&mut line)).await {
                Ok(Ok(0)) => break, // EOF: the server closed stdout and exited.
                Ok(Ok(_)) => {}
                Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
                Err(_) => {
                    panic!("timed out draining the child's stdout after the final response")
                }
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value: Value =
                serde_json::from_str(trimmed).expect("every tail stdout line must be JSON");
            assert_eq!(
                value.get("jsonrpc").and_then(Value::as_str),
                Some("2.0"),
                "a non-JSON-RPC object leaked onto the tail of stdout: {trimmed}"
            );
        }

        // stdout closed (EOF above), so the server is exiting; assert a clean,
        // successful self-exit — the concrete "no orphaned process" claim.
        match tokio::time::timeout(BUDGET, self.child.wait()).await {
            Ok(Ok(status)) => {
                assert!(
                    status.success(),
                    "after a clean client disconnect the server must exit successfully, \
                     got {status:?}"
                );
            }
            Ok(Err(error)) => panic!("waiting on the child failed: {error}"),
            Err(_) => panic!("the child did not exit within {BUDGET:?} — a likely orphan"),
        }
    }
}

/// Assert a JSON-RPC response is an error with the expected code.
fn assert_error(response: &Value, expected_code: i32, context: &str) {
    let error = response
        .get("error")
        .expect("{context}: expected an error response, got {response}");
    let code = error
        .get("code")
        .and_then(Value::as_i64)
        .expect("an error response carries a numeric code");
    assert_eq!(
        code, expected_code as i64,
        "{context}: expected error code {expected_code}, got {code} ({response})"
    );
    // Every protocol error carries a human-readable message.
    assert!(
        error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| !m.is_empty()),
        "an error response carries a message: {response}"
    );
}

// ---------------------------------------------------------------------------
// [059] AC2 — cancellation / EOF: a pipelined burst exits cleanly with no
// orphaned work, and the handlers don't block on per-request indexing/parsing.
// ---------------------------------------------------------------------------

/// [059] AC2: cancellation / EOF exits cleanly with **no orphaned work**, and
/// the handlers don't block on per-request indexing or parsing.
///
/// The companion [`stdio_lifecycle.rs`](stdio_lifecycle.rs) proves a clean
/// *single* connect/disconnect. This test goes further: it drives a **pipelined
/// burst** — many requests in flight at once — and proves the session still
/// cancels cleanly. The two halves of the criterion:
///
/// 1. **Handlers don't block on per-request work.** A burst of diverse requests
///    — every one of the five tools and both resources, several at a time — is
///    written to stdin back to back, with no response read in between. Each
///    handler resolves by reading the immutable snapshot built once at startup
///    (`DocsServer`'s `&self` handlers are `Send` + `Sync` and share it by
///    reference; `mcp::tests::handler_request_futures_are_send` is the static
///    proof), so a large concurrent burst drains without a per-request indexing
///    or parsing stall — the observable consequence of "indexing/parsing happens
///    at snapshot build time, not per call." Every response is matched to its
///    request `id` and checked for shape, proving no response is mixed,
///    corrupted, or lost while many are in flight.
///
/// 2. **Cancelling the session (EOF) exits cleanly, no orphaned work.** Once
///    every in-flight response is delivered, the test closes its side of stdin —
///    the stdio transport's end-of-session signal. The server then drains any
///    tail output, self-exits with status 0, and writes nothing to the protocol
///    stream that is not JSON-RPC 2.0 — no half-processed request is left
///    dangling and no process is leaked.
///
/// The check is hermetic: a temp `--data-dir`, and `serve` loads the bundled
/// snapshot in-memory (no network, no host cache). `kill_on_drop` is the safety
/// net that reaps the child on a panic, but the assertions prove a graceful
/// self-exit, not a forced kill.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_burst_exits_cleanly_on_eof_without_orphaned_work() {
    use std::collections::HashMap;
    use tokio::io::AsyncReadExt;
    use tokio::time::Instant;

    let data_dir = fresh_data_dir();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("serve")
        .arg("--data-dir")
        .arg(&data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the test harness must be able to launch the `serve` binary");

    // Take the piped handles out before the writer/reader tasks borrow them, so
    // we never move a handle we are about to use (and `child` stays available
    // for the final `wait()`).
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let mut reader = tokio::io::BufReader::new(stdout);
    let deadline = Instant::now() + BUDGET;

    // A stderr drain runs the whole time, so a full stderr buffer can never make
    // the child block on a diagnostic while we are reading stdout.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        buf
    });

    // (0) The initialize handshake + `notifications/initialized`, the way a
    //     conforming MCP client does — so the runtime is up before the burst.
    write_request(
        &mut stdin,
        0,
        "initialize",
        &json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "stdio-mcp-cancellation-test", "version": "0.0.1" },
        }),
    )
    .await;
    write_notify(&mut stdin, "notifications/initialized").await;
    let init = read_response_until(&mut reader, 0, deadline).await;
    assert_eq!(
        init.get("result")
            .and_then(|result| result.get("protocolVersion"))
            .and_then(Value::as_str),
        Some(PROTOCOL_VERSION),
        "the handshake must echo the negotiated protocol version"
    );

    // (1) The pipelined burst: every tool and both resources, several at a time,
    //     each with a distinct id. The writer writes them all back to back (no
    //     response read in between) while the reader collects every response by
    //     id.
    let plan = burst_plan();
    let frames: Vec<String> = plan
        .iter()
        .enumerate()
        .map(|(i, (method, params, _))| request_frame(i as u64 + 1, method, params))
        .collect();
    let expected_ids: Vec<u64> = (1..=plan.len() as u64).collect();
    let expected_key: HashMap<u64, &str> = plan
        .iter()
        .enumerate()
        .map(|(i, (_, _, key))| (i as u64 + 1, *key))
        .collect();

    // The writer holds stdin open until the reader has every response, so EOF
    // (dropping stdin) happens only *after* the burst is fully answered — never
    // mid-flight — and the "clean exit" below is a clean disconnect, not a
    // truncation of in-flight work.
    let (drain_tx, drain_rx) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn(async move {
        for frame in &frames {
            stdin
                .write_all(frame.as_bytes())
                .await
                .expect("writing a pipelined request to the child's stdin must not fail");
            stdin
                .flush()
                .await
                .expect("flushing the child's stdin must not fail");
        }
        // Park on the reader's "I have every response" signal, then fall out of
        // the task — dropping `stdin` closes the child's stdin (the EOF).
        let _ = drain_rx.await;
    });

    // (2) Read every burst response, matching by id, asserting each is a
    //     JSON-RPC 2.0 success of its expected shape — no mixing, no corruption,
    //     nothing lost while many are in flight.
    let mut got: HashMap<u64, Value> = HashMap::new();
    while expected_ids.iter().any(|id| !got.contains_key(id)) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out waiting for the burst: got {}/{} responses",
                got.len(),
                plan.len()
            );
        }
        let mut line = String::new();
        match tokio::time::timeout(remaining, reader.read_line(&mut line)).await {
            Ok(Ok(0)) => panic!(
                "the server closed stdout before answering the burst \n                 \
                 (got {}/{} responses) — a disconnected server",
                got.len(),
                plan.len()
            ),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
            Err(_) => panic!("timed out waiting for the burst responses"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed).expect("every stdout line must be JSON");
        assert_eq!(
            value.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "a non-JSON-RPC object leaked onto stdout: {trimmed}"
        );
        // A response (has an id) is stored; a notification (no id) is skipped. A
        // duplicate id is a protocol violation the server must not produce.
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            assert!(
                got.insert(id, value).is_none(),
                "the server sent a duplicate response for id {id}"
            );
        }
    }

    // Every burst response is a success of its expected shape — no orphaned,
    // mixed, or corrupted result.
    for (id, response) in &got {
        assert!(
            response.get("error").is_none(),
            "burst request {id} must succeed, not error: {response}"
        );
        let key = expected_key[id];
        assert!(
            response
                .get("result")
                .and_then(|result| result.get(key))
                .is_some(),
            "burst response {id} must carry its `{key}` result (no mixing/corruption)"
        );
    }

    // (3) EOF: tell the writer to release stdin, then confirm the graceful,
    //     successful self-exit with no orphaned process.
    let _ = drain_tx.send(());
    writer
        .await
        .expect("the pipelined writer task must not panic");

    // Drain any tail the server writes after the final response (it may emit a
    // trailing notification); every tail line must still be JSON-RPC 2.0, and
    // EOF ends the drain when the server closes stdout as it exits.
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out draining the child's stdout after the burst");
        }
        let mut line = String::new();
        match tokio::time::timeout(remaining, reader.read_line(&mut line)).await {
            Ok(Ok(0)) => break, // EOF: the server closed stdout and exited.
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
            Err(_) => panic!("timed out draining the child's stdout after the burst"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_str(trimmed).expect("every tail stdout line must be JSON");
        assert_eq!(
            value.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "a non-JSON-RPC object leaked onto the tail of stdout: {trimmed}"
        );
    }

    // The concrete "no orphaned process" claim: a clean, successful self-exit.
    let status = match tokio::time::timeout(BUDGET, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => panic!("waiting on the child failed: {error}"),
        Err(_) => panic!("the child did not exit within {BUDGET:?} — a likely orphan"),
    };
    assert!(
        status.success(),
        "after a clean EOF disconnect the server must exit successfully, got {status:?}"
    );

    // No orphaned *or* panicked work: the diagnostics carry no panic. A panic
    // already forces a non-zero exit (caught above); this makes the "no orphaned
    // work" claim explicit on the diagnostic stream too.
    let stderr_bytes = stderr_task.await.expect("the stderr drain must finish");
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    assert!(
        !stderr.contains("panic"),
        "the server must not panic on EOF/cancellation; stderr: {stderr}"
    );
}

/// Build the pipelined burst plan: every one of the five tools and both
/// resources, several at a time, each a *valid* request (so every response is a
/// success). Each entry is `(method, params, expected_result_key)`: the five
/// tool calls surface `result.structuredContent`, the two resource reads
/// surface `result.contents`.
fn burst_plan() -> Vec<(String, Value, &'static str)> {
    let section_uri = section_resource_uri("api-guidelines/about#rust-api-guidelines");
    let mut plan: Vec<(String, Value, &'static str)> = Vec::new();
    // Two interleaved rounds of the whole surface — a diverse, concurrent burst.
    for _ in 0..2 {
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "list_sources", "arguments": {} }),
            "structuredContent",
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "search_docs", "arguments": { "query": "C-CONV" } }),
            "structuredContent",
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "search_docs", "arguments": { "query": "Rust", "limit": 1 } }),
            "structuredContent",
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "get_section", "arguments": { "section_id": "api-guidelines/about#rust-api-guidelines" } }),
            "structuredContent",
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "get_api_checklist", "arguments": { "category": "Naming" } }),
            "structuredContent",
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "get_command_guidance", "arguments": { "command": "cargo build" } }),
            "structuredContent",
        ));
        plan.push((
            "resources/read".to_string(),
            json!({ "uri": CATALOG_URI }),
            "contents",
        ));
        plan.push((
            "resources/read".to_string(),
            json!({ "uri": &section_uri }),
            "contents",
        ));
    }
    plan
}

/// Encode one numbered JSON-RPC 2.0 request as a newline-framed string.
fn request_frame(id: u64, method: &str, params: &Value) -> String {
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    format!(
        "{}\n",
        serde_json::to_string(&message).expect("encoding a hand-built JSON value must not fail")
    )
}

/// Write one numbered JSON-RPC request frame to the child's stdin and flush.
async fn write_request(
    stdin: &mut tokio::process::ChildStdin,
    id: u64,
    method: &str,
    params: &Value,
) {
    let frame = request_frame(id, method, params);
    stdin
        .write_all(frame.as_bytes())
        .await
        .expect("writing a JSON-RPC request to the child's stdin must not fail");
    stdin
        .flush()
        .await
        .expect("flushing the child's stdin must not fail");
}

/// Write a JSON-RPC notification frame (no id, no response) and flush.
async fn write_notify(stdin: &mut tokio::process::ChildStdin, method: &str) {
    let message = json!({ "jsonrpc": "2.0", "method": method });
    let frame =
        serde_json::to_string(&message).expect("encoding a hand-built JSON value must not fail");
    stdin
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .expect("writing a JSON-RPC notification to the child's stdin must not fail");
    stdin
        .flush()
        .await
        .expect("flushing the child's stdin must not fail");
}

/// Read stdout lines until the response whose `id` matches, asserting every line
/// is a JSON-RPC 2.0 message; returns that response. A per-read deadline keeps a
/// hung server from hanging the test forever.
async fn read_response_until(
    reader: &mut tokio::io::BufReader<tokio::process::ChildStdout>,
    id: u64,
    deadline: tokio::time::Instant,
) -> Value {
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            panic!("timed out waiting for the response to id {id}");
        }
        let mut line = String::new();
        match tokio::time::timeout(remaining, reader.read_line(&mut line)).await {
            Ok(Ok(0)) => {
                panic!("the server closed stdout before answering id {id} — a disconnected server")
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
            Err(_) => panic!("timed out waiting for the response to id {id}"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed).expect("every stdout line must be JSON");
        assert_eq!(
            value.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "a non-JSON-RPC object leaked onto stdout: {trimmed}"
        );
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return value;
        }
    }
}

// ---------------------------------------------------------------------------
// [175] AC4 — large guidance inputs under a concurrent burst.
//
// The companion [`concurrent_burst_exits_cleanly_on_eof_without_orphaned_work`]
// above exercises a *small, diverse* burst (one page per tool). This test goes
// to the **worst case the issue reports**: the most-cited command, `rustfmt`
// (50 cited sections in the shipped corpus), served at the **largest valid page**
// under the [`MAX_RESPONSE_BYTES`](crate::pagination::MAX_RESPONSE_BYTES) cap —
// and then a **continuation page** of that same large guidance input. The
// regression the issue #175 reports is that each of those 15 cited sections
// rebuilt the O(corpus) index, so one large guidance call was ~15× O(corpus). With
// the index now built once per snapshot, these large, multi-section inputs must
// drain under a concurrent burst with **no per-request rebuild stall**, the
// continuation page must resolve through the same shared index, and the session
// must still cancel cleanly (EOF → graceful self-exit, no orphaned work, no
// panic).
//
// The check is hermetic: a temp `--data-dir`, and `serve` loads the bundled
// snapshot in-memory (no network, no host cache). `kill_on_drop` is the safety
// net that reaps the child on a panic, but the assertions prove a graceful
// self-exit, not a forced kill. The test is `#[ignore]`d **only** when the
// machine is under heavy parallel load; in the ordinary serial suite it runs.
// ---------------------------------------------------------------------------

/// A large but valid `get_command_guidance` request for the bundled `rustfmt`
/// corpus. The wire budget can return a shorter page and a real continuation.
const LARGE_GUIDANCE_LIMIT: usize = 12;
/// The worst-supported command — the most-cited (`rustfmt`, 50 sections in the
/// shipped corpus), the one whose per-section index rebuilds the issue reports.
const WORST_GUIDANCE_COMMAND: &str = "rustfmt";
/// The minimum number of sections a "large" guidance page must actually carry, so
/// a fast empty / one-section page can never masquerade as the large payload.
const MIN_LARGE_GUIDANCE_SECTIONS: u64 = 10;

/// The large-guidance pipelined burst plan. Each entry is
/// `(method, params, expected_result_key, min_sections)`: `min_sections` is the
/// smallest `sections` array a guidance response must carry to count as the large
/// payload (0 for non-guidance entries, which only need their `structuredContent` /
/// `contents` result present). The plan interleaves the worst command at the
/// largest valid page with the other four tools and both resources, several times,
/// so the burst is both **large** (the multi-section guidance payloads) and
/// **concurrent** (every frame is written back to back, no response read between).
fn large_guidance_plan() -> Vec<(String, Value, &'static str, u64)> {
    let section_uri = section_resource_uri("api-guidelines/about#rust-api-guidelines");
    let mut plan: Vec<(String, Value, &'static str, u64)> = Vec::new();
    // Three interleaved rounds so the large guidance payloads are several at a time.
    for _ in 0..3 {
        plan.push((
            "tools/call".to_string(),
            json!({
                "name": "get_command_guidance",
                "arguments": { "command": WORST_GUIDANCE_COMMAND, "limit": LARGE_GUIDANCE_LIMIT },
            }),
            "structuredContent",
            MIN_LARGE_GUIDANCE_SECTIONS,
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "list_sources", "arguments": {} }),
            "structuredContent",
            0,
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "search_docs", "arguments": { "query": "C-CONV" } }),
            "structuredContent",
            0,
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "get_section", "arguments": { "section_id": "api-guidelines/about#rust-api-guidelines" } }),
            "structuredContent",
            0,
        ));
        plan.push((
            "tools/call".to_string(),
            json!({ "name": "get_api_checklist", "arguments": { "category": "Naming" } }),
            "structuredContent",
            0,
        ));
        plan.push((
            "resources/read".to_string(),
            json!({ "uri": CATALOG_URI }),
            "contents",
            0,
        ));
        plan.push((
            "resources/read".to_string(),
            json!({ "uri": &section_uri }),
            "contents",
            0,
        ));
    }
    plan
}

/// [175] AC4: large, multi-section guidance inputs drain under a concurrent burst
/// and the session still cancels cleanly. See the section header above.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_large_guidance_burst_responds_and_shuts_down_cleanly() {
    use std::collections::HashMap;
    use tokio::io::AsyncReadExt;
    use tokio::time::Instant;

    let data_dir = fresh_data_dir();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("serve")
        .arg("--data-dir")
        .arg(&data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the test harness must be able to launch the `serve` binary");

    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let mut reader = tokio::io::BufReader::new(stdout);
    let deadline = Instant::now() + BUDGET;

    // A stderr drain runs the whole time, so a full stderr buffer can never make
    // the child block on a diagnostic while we are reading stdout.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        buf
    });

    // (0) The initialize handshake + `notifications/initialized`, so the runtime
    //     (and the once-built snapshot index) is up before the burst.
    write_request(
        &mut stdin,
        0,
        "initialize",
        &json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "stdio-mcp-large-guidance-test", "version": "0.0.1" },
        }),
    )
    .await;
    write_notify(&mut stdin, "notifications/initialized").await;
    let init = read_response_until(&mut reader, 0, deadline).await;
    assert_eq!(
        init.get("result")
            .and_then(|result| result.get("protocolVersion"))
            .and_then(Value::as_str),
        Some(PROTOCOL_VERSION),
        "the handshake must echo the negotiated protocol version"
    );

    // (1) The large-guidance pipelined burst: the worst command at the largest
    //     valid page, interleaved with the other tools and both resources, every
    //     frame written back to back with no response read in between.
    let plan = large_guidance_plan();
    let frames: Vec<String> = plan
        .iter()
        .enumerate()
        .map(|(i, (method, params, _, _))| request_frame(i as u64 + 1, method, params))
        .collect();
    let expected_ids: Vec<u64> = (1..=plan.len() as u64).collect();
    let expected_key: HashMap<u64, &str> = plan
        .iter()
        .enumerate()
        .map(|(i, (_, _, key, _))| (i as u64 + 1, *key))
        .collect();
    let expected_min_sections: HashMap<u64, u64> = plan
        .iter()
        .enumerate()
        .map(|(i, (_, _, _, min))| (i as u64 + 1, *min))
        .collect();

    // The writer holds stdin open until the burst (and any continuation) is fully
    // answered, so EOF (dropping stdin) happens only *after* — never mid-flight —
    // and the "clean exit" below is a clean disconnect, not a truncation of
    // in-flight work. Post-burst frames (the continuation) are handed to the
    // writer through `act_tx`: `Some(frame)` writes it, `None` is the EOF signal.
    let (act_tx, mut act_rx) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
    let writer = tokio::spawn(async move {
        for frame in &frames {
            stdin
                .write_all(frame.as_bytes())
                .await
                .expect("writing a pipelined request to the child's stdin must not fail");
            stdin
                .flush()
                .await
                .expect("flushing the child's stdin must not fail");
        }
        while let Some(action) = act_rx.recv().await {
            match action {
                Some(frame) => {
                    stdin
                        .write_all(frame.as_bytes())
                        .await
                        .expect("writing the continuation to the child's stdin must not fail");
                    stdin
                        .flush()
                        .await
                        .expect("flushing the child's stdin must not fail");
                }
                None => break, // EOF: fall out, dropping stdin closes the session.
            }
        }
    });

    // (2) Read every burst response, matching by id, asserting each is a JSON-RPC
    //     2.0 success of its expected shape — no mixing, no corruption, nothing
    //     lost while many large requests are in flight.
    let mut got: HashMap<u64, Value> = HashMap::new();
    while expected_ids.iter().any(|id| !got.contains_key(id)) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "timed out waiting for the large-guidance burst: got {}/{} responses",
                got.len(),
                plan.len()
            );
        }
        let mut line = String::new();
        match tokio::time::timeout(remaining, reader.read_line(&mut line)).await {
            Ok(Ok(0)) => panic!(
                "the server closed stdout before answering the burst \n                 \
                 (got {}/{} responses) — a disconnected server",
                got.len(),
                plan.len()
            ),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
            Err(_) => panic!("timed out waiting for the burst responses"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed).expect("every stdout line must be JSON");
        assert_eq!(
            value.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "a non-JSON-RPC object leaked onto stdout: {trimmed}"
        );
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            assert!(
                got.insert(id, value).is_none(),
                "the server sent a duplicate response for id {id}"
            );
        }
    }

    // Every burst response is a success of its expected shape, and the large
    // guidance payloads actually carry many sections (a fast empty / one-section
    // page must never masquerade as the large input).
    for (id, response) in &got {
        assert!(
            response.get("error").is_none(),
            "burst request {id} must succeed, not error: {response}"
        );
        let key = expected_key[id];
        let result = response
            .get("result")
            .and_then(|result| result.get(key))
            .expect("burst response must carry its result");
        if let Some(min) = expected_min_sections.get(id).filter(|min| **min > 0) {
            // For a guidance response `key` is `structuredContent`, so `result`
            // is already that object and its `sections` array is the payload.
            let sections = result
                .get("sections")
                .and_then(Value::as_array)
                .unwrap_or_else(|| {
                    panic!("large guidance response {id} must carry a `sections` array")
                });
            assert!(
                sections.len() >= *min as usize,
                "large guidance response {id} carried only {} section(s) — expected >= {min} \
                 (a fast empty/short page must not stand in for the large payload)",
                sections.len()
            );
        }
    }

    // (3) Continuation of a large guidance input: resume a *guidance* page's
    //     `next_cursor` through the same shared index (issue #175), so it returns
    //     the remaining cited sections as a second large page. The continuation
    //     frame is a `get_command_guidance` call, whose continuation cursor is
    //     minted under `Operation::Catalog`; the server rejects a cursor whose
    //     operation does not match the current one, so the cursor must come from
    //     one of the burst's *guidance* responses — not from another tool that
    //     also carries a cursor (e.g. `get_api_checklist`, `Operation::Checklist`).
    //     The guidance entries are exactly the plan entries that demand the large
    //     `min_sections` payload, so filtering on that identifies them precisely.
    let guidance_ids: Vec<u64> = plan
        .iter()
        .enumerate()
        .filter_map(|(i, (_, _, _, min))| (*min > 0).then_some(i as u64 + 1))
        .collect();
    let next_cursor = got
        .iter()
        .filter(|(id, _)| guidance_ids.contains(id))
        .find_map(|(_, response)| {
            response
                .get("result")
                .and_then(|r| r.get("structuredContent"))
                .and_then(|sc| sc.get("next_cursor"))
                .filter(|c| !c.is_null())
        })
        .expect("at least one large guidance page must carry a continuation cursor")
        .clone();
    // Hand the continuation frame to the writer so it is written with stdin still
    // open (the burst is fully drained before the continuation, which is before
    // EOF); the writer then writes it and flushes.
    act_tx
        .send(Some(request_frame(plan.len() as u64 + 1, "tools/call", &json!({
            "name": "get_command_guidance",
            "arguments": { "command": WORST_GUIDANCE_COMMAND, "limit": LARGE_GUIDANCE_LIMIT, "cursor": next_cursor },
        }))))
        .expect("the writer task must still be alive to take the continuation frame");
    let continuation_response =
        read_response_until(&mut reader, plan.len() as u64 + 1, deadline).await;
    assert!(
        continuation_response.get("error").is_none(),
        "the large-guidance continuation must succeed, not error: {continuation_response}"
    );
    let cont_sections = continuation_response
        .get("result")
        .and_then(|r| r.get("structuredContent"))
        .and_then(|sc| sc.get("sections"))
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("the continuation must carry a `sections` array"));
    assert!(
        !cont_sections.is_empty(),
        "the large-guidance continuation must return the remaining cited sections"
    );

    // (4) EOF: tell the writer to close stdin, then confirm the graceful, successful
    //     self-exit with no orphaned process — even after the large burst.
    act_tx
        .send(None)
        .expect("the writer task must still be alive to take the EOF signal");
    writer
        .await
        .expect("the pipelined writer task must not panic");

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out draining the child's stdout after the burst");
        }
        let mut line = String::new();
        match tokio::time::timeout(remaining, reader.read_line(&mut line)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("reading the child's stdout failed: {error}"),
            Err(_) => panic!("timed out draining the child's stdout after the burst"),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_str(trimmed).expect("every tail stdout line must be JSON");
        assert_eq!(
            value.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "a non-JSON-RPC object leaked onto the tail of stdout: {trimmed}"
        );
    }

    let status = match tokio::time::timeout(BUDGET, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => panic!("waiting on the child failed: {error}"),
        Err(_) => panic!("the child did not exit within {BUDGET:?} — a likely orphan"),
    };
    assert!(
        status.success(),
        "after a clean EOF disconnect the server must exit successfully, got {status:?}"
    );

    // No orphaned *or* panicked work on the diagnostic stream.
    let stderr_bytes = stderr_task.await.expect("the stderr drain must finish");
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    assert!(
        !stderr.contains("panic"),
        "the server must not panic on EOF/cancellation; stderr: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// #199 — the command-catalog page resource is readable and paginable over the
// real stdio surface. The catalog resource and `list_sources` advertise the
// concrete command-catalog URI (`rust-docs://snapshots/{snapshot}/commands`);
// this is the exact read a client follows, proved against the *real* spawned
// `serve` binary:
//
//   * **Both discovery surfaces serve the first page.** The catalog resource's
//     `resource_uris` and `list_sources`'s `command_catalog_uri` name the same
//     URI, and reading it yields a successful, cap-bounded `CommandPageView`.
//   * **The walk follows only returned URIs.** Starting at the exact catalog
//     URI, every subsequent page is read from the previous page's
//     `next_page_uri` — nothing is re-derived. The concatenated keys are the
//     same snapshot's full inventory in catalog order (no gaps, no duplicates,
//     no repeated page), every entry keeps its purpose and its cited upstream
//     sections, and the final page carries no continuation of either form.
//     The bundled fixture is large enough that the byte-bounded reader splits
//     it across pages, so the walk is a multi-page walk.
//   * **The root catalog's own continuation is exercised.** The root catalog
//     page is count-truncated at the default limit, so it advertises a concrete
//     `?cursor=` continuation URI; reading that URI resumes the catalog stream
//     immediately after the root page.
//   * **The five-tool / section-resource surfaces still work** through the same
//     session (the regression half of the issue's AC).
//
// The companion rejection test proves the typed rejections over the same wire:
// a malformed cursor, a duplicate `cursor` key, a wrong-operation token, a
// wrong-snapshot token, a foreign-snapshot URI, and an over-cap URI each yield
// a bounded, version-appropriate `INVALID_PARAMS`.
// ---------------------------------------------------------------------------

/// Percent-encode a cursor token exactly as the server's `?cursor=` component
/// carries it: every byte outside the unreserved set `A-Za-z0-9-._~`.
fn percent_encode_cursor_token(token: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(token.len());
    for byte in token.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push('%');
                encoded.push(HEX[usize::from(byte >> 4)] as char);
                encoded.push(HEX[usize::from(byte & 0x0F)] as char);
            }
        }
    }
    encoded
}

/// A hand-built, well-formed catalog cursor token bound to the given
/// operation, snapshot, and offset — the shape the server mints, so a
/// foreign-cursor rejection proof can vary exactly one bound field.
fn hand_built_catalog_token(op: &str, snapshot: &str, offset: usize) -> String {
    format!(
        "{{\"kind\":\"rmcp-cursor\",\"version\":1,\"op\":\"{op}\",\"filter\":\"all\",\
         \"query\":null,\"snapshot\":\"{snapshot}\",\"offset\":{offset}}}"
    )
}

/// A hand-built, well-formed *compact-form* catalog continuation token
/// (issue #206) bound to `op` at `offset` — the shape the catalog resource mints
/// for its URI continuations. The compact binding carries no snapshot field (the
/// URI path carries the snapshot binding), so a foreign-cursor proof varies
/// exactly one bound field, as with the full-form helper.
fn hand_built_compact_catalog_token(op: &str, offset: usize) -> String {
    format!(
        "{{\"kind\":\"rmcp-cursor\",\"version\":1,\"op\":\"{op}\",\"filter\":\"all\",\
         \"query\":null,\"offset\":{offset}}}"
    )
}

/// Parse the JSON payload a successful `resources/read` response carries in
/// `contents[0].text`, failing with `context` on any shape mismatch.
fn resource_text_payload(response: &Value, context: &str) -> Value {
    assert_eq!(
        response.get("error"),
        None,
        "{context}: the resource read must succeed: {response}"
    );
    let contents = response["result"]["contents"]
        .as_array()
        .expect("`contents` is an array");
    let text = contents[0]["text"]
        .as_str()
        .expect("`contents[0].text` is a JSON string");
    serde_json::from_str(text).unwrap_or_else(|e| {
        panic!("{context}: the resource payload must parse as JSON ({e}): {text}")
    })
}

/// #199: the command-catalog page resource is readable from both discovery
/// surfaces and walks losslessly over the real stdio surface, following only
/// the URIs each page returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_catalog_page_is_readable_and_walkable_over_stdio() {
    let mut client = Client::new().await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");

    // ---- Discovery surface A: the catalog resource. ------------------------
    let catalog = client.read_resource(CATALOG_URI).await;
    assert_eq!(
        catalog.get("error"),
        None,
        "the catalog resource must read: {catalog}"
    );
    let catalog_bytes = serialized_frame_bytes(&catalog);
    assert!(
        catalog_bytes <= MAX_RESPONSE_BYTES,
        "the catalog resource frame must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
         but was {catalog_bytes} bytes"
    );
    let catalog_payload = resource_text_payload(&catalog, "the catalog resource");
    assert_eq!(
        catalog_payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the catalog names the active snapshot"
    );
    let resource_uris = catalog_payload["resource_uris"]
        .as_array()
        .expect("the catalog advertises concrete resource URIs");
    assert_eq!(
        resource_uris[0],
        json!(catalog_uri),
        "the catalog's first concrete resource URI is the command-catalog page URI"
    );
    // The root page is count-truncated at the default limit against the
    // bundled corpus, so it carries both continuation forms.
    assert_eq!(
        catalog_payload["truncated"],
        json!(true),
        "the root catalog page is truncated at the default limit"
    );
    let root_next_uri = catalog_payload["next_page_uri"]
        .as_str()
        .expect("a truncated root catalog advertises the concrete next-page URI");
    assert!(
        root_next_uri.starts_with(&format!("{catalog_uri}?cursor=")),
        "the root continuation is the command-catalog URI carrying the \
         percent-encoded token, got {root_next_uri}"
    );
    assert!(
        catalog_payload["next_cursor"].is_string(),
        "the truncated root catalog also carries the raw cursor token"
    );
    let root_keys: Vec<String> = catalog_payload["commands"]
        .as_array()
        .expect("the catalog page carries command entries")
        .iter()
        .filter_map(|entry| entry["key"].as_str().map(str::to_string))
        .collect();
    assert!(
        !root_keys.is_empty(),
        "the root catalog page carries its first page of entries"
    );

    // ---- Discovery surface B: `list_sources` names the same URI and the
    // full ordered inventory the walk must reproduce. ------------------------
    let list = client.call_tool("list_sources", json!({})).await;
    assert_eq!(list.get("error"), None, "list_sources must succeed: {list}");
    let list_structured = &list["result"]["structuredContent"];
    assert_eq!(
        list_structured["command_catalog_uri"],
        json!(catalog_uri),
        "list_sources names the same command-catalog URI the catalog resource \
         advertises"
    );
    let inventory: Vec<String> = list_structured["commands"]
        .as_array()
        .expect("list_sources carries the command keys")
        .iter()
        .filter_map(|key| key.as_str().map(str::to_string))
        .collect();
    assert!(
        !inventory.is_empty(),
        "the active snapshot's command inventory is non-empty"
    );
    let unique_inventory: std::collections::BTreeSet<&String> = inventory.iter().collect();
    assert_eq!(
        unique_inventory.len(),
        inventory.len(),
        "the inventory has no duplicate keys"
    );

    // ---- The root catalog's own continuation is exercised. -----------------
    let root_resume = client.read_resource(root_next_uri).await;
    assert_eq!(
        root_resume.get("error"),
        None,
        "the root catalog's continuation URI must read: {root_resume}"
    );
    let root_resume_bytes = serialized_frame_bytes(&root_resume);
    assert!(
        root_resume_bytes <= MAX_RESPONSE_BYTES,
        "the root continuation frame must stay under the {MAX_RESPONSE_BYTES}-byte \
         cap, but was {root_resume_bytes} bytes"
    );
    let root_resume_payload = resource_text_payload(&root_resume, "the root continuation");
    assert_eq!(
        root_resume_payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the resumed page is read from the same snapshot"
    );
    let resumed_first_key = root_resume_payload["commands"]
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| entry["key"].as_str())
        .expect("the resumed page carries entries");
    assert_eq!(
        resumed_first_key,
        inventory.get(root_keys.len()).cloned().unwrap_or_default(),
        "the root continuation resumes immediately after the root page"
    );

    // ---- Both surfaces serve the identical first page. ---------------------
    let first_from_catalog = client
        .read_resource(resource_uris[0].as_str().expect("a URI"))
        .await;
    let first_from_list = client
        .read_resource(
            list_structured["command_catalog_uri"]
                .as_str()
                .expect("a URI"),
        )
        .await;
    let first_payload = resource_text_payload(&first_from_catalog, "the first page");
    let list_payload = resource_text_payload(&first_from_list, "the first page");
    assert_eq!(
        first_payload, list_payload,
        "both discovery surfaces serve the identical first page"
    );
    assert_eq!(
        first_payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the first page names the active snapshot"
    );
    assert_eq!(
        first_payload["truncated"],
        json!(true),
        "the bundled fixture byte-splits: the first page is truncated"
    );
    assert!(
        first_payload["next_cursor"].is_string(),
        "the first page carries the raw continuation token"
    );
    let first_next_uri = first_payload["next_page_uri"]
        .as_str()
        .expect("the truncated first page carries the concrete continuation URI");
    assert!(
        first_next_uri.starts_with(&format!("{catalog_uri}?cursor=")),
        "the continuation is the command-catalog URI carrying the percent-encoded \
         token, got {first_next_uri}"
    );

    // ---- The walk: start at the exact catalog URI and follow only the URIs
    // each page returns, collecting every page. -------------------------------
    let mut walked: Vec<String> = Vec::new();
    let mut visited_uris: Vec<String> = Vec::new();
    let mut pages = 0usize;
    let mut next_uri = Some(catalog_uri.clone());
    while let Some(uri) = next_uri {
        assert!(
            !visited_uris.contains(&uri),
            "the walk repeats a page URI ({uri}); a continuation must always advance"
        );
        visited_uris.push(uri.clone());
        let response = client.read_resource(&uri).await;
        assert_eq!(
            response.get("error"),
            None,
            "the page at {uri} must read: {response}"
        );
        let bytes = serialized_frame_bytes(&response);
        assert!(
            bytes <= MAX_RESPONSE_BYTES,
            "the page frame at {uri} must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
             but was {bytes} bytes"
        );
        let payload = resource_text_payload(&response, &format!("the page at {uri}"));
        assert_eq!(
            payload["snapshot_id"],
            json!(SNAPSHOT_ID),
            "every page is read from the same snapshot"
        );
        let entries = payload["commands"]
            .as_array()
            .expect("every page carries its command entries");
        for entry in entries {
            let key = entry["key"].as_str().expect("every entry carries its key");
            walked.push(key.to_string());
            assert!(
                entry["purpose"]
                    .as_str()
                    .is_some_and(|purpose| !purpose.is_empty()),
                "every entry keeps its purpose: {entry}"
            );
            let upstream = entry["upstream_sections"].as_array();
            assert!(
                upstream.is_some_and(|sections| !sections.is_empty()),
                "every entry keeps its cited upstream sections: {entry}"
            );
        }
        let truncated = payload["truncated"]
            .as_bool()
            .expect("every page carries its truncation flag");
        pages += 1;
        if truncated {
            assert!(
                payload["next_cursor"].is_string(),
                "a truncated page carries the raw continuation token: {payload}"
            );
            next_uri = match payload["next_page_uri"].as_str() {
                Some(uri) => Some(uri.to_string()),
                None => {
                    panic!("a truncated page carries the concrete continuation URI: {payload}")
                }
            };
        } else {
            // The final page carries no continuation of either form.
            assert!(
                payload.get("next_cursor").is_none(),
                "the final page carries no next_cursor: {payload}"
            );
            assert!(
                payload.get("next_page_uri").is_none(),
                "the final page carries no next_page_uri: {payload}"
            );
            next_uri = None;
        }
        assert!(
            pages <= 64,
            "the walk must terminate within a bounded page count"
        );
    }

    // ---- The walk reproduced the full inventory, in order, losslessly. -----
    assert!(
        pages >= 2,
        "the bundled fixture must byte-split into at least two pages, got {pages}"
    );
    assert_eq!(
        walked, inventory,
        "the walk concatenates to the same snapshot's full inventory in catalog \
         order — no gaps, no duplicates, no repeats"
    );
    assert_eq!(
        &walked[..root_keys.len()],
        root_keys.as_slice(),
        "the root catalog page is the walk's prefix"
    );

    // ---- The neighbouring surfaces still work through the same session. ----
    let section = client
        .read_resource(&section_resource_uri(
            "api-guidelines/about#rust-api-guidelines",
        ))
        .await;
    assert_eq!(
        section.get("error"),
        None,
        "section resources still read: {section}"
    );
    let guidance = client
        .call_tool("get_command_guidance", json!({ "command": walked[0] }))
        .await;
    assert_eq!(
        guidance.get("error"),
        None,
        "get_command_guidance still serves a walked command: {guidance}"
    );
    let guidance_bytes = serialized_frame_bytes(&guidance);
    assert!(
        guidance_bytes <= MAX_RESPONSE_BYTES,
        "the guidance frame must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
         but was {guidance_bytes} bytes"
    );

    client.close_and_wait_clean().await;
}

/// #199: the command-catalog page's typed rejections are bounded,
/// version-appropriate `INVALID_PARAMS` errors over the real stdio surface —
/// a malformed cursor token, a duplicate `cursor` query key, a wrong-operation
/// token, a wrong-snapshot token, a foreign-snapshot URI, an over-cap URI, and
/// a compact-form token bound to another operation (issue #206). A valid page
/// still reads after every rejection: none of them corrupts the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_catalog_page_rejections_are_bounded_errors_over_stdio() {
    let mut client = Client::new().await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");

    // 1. A malformed continuation token: a well-formed URI whose token is not
    //    a well-formed cursor of this build.
    let uri = format!(
        "{catalog_uri}?cursor={}",
        percent_encode_cursor_token("not-a-cursor")
    );
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a malformed continuation cursor is INVALID_PARAMS",
    );
    assert!(
        response["error"]["data"].get("malformed").is_some(),
        "the malformed-cursor error names the typed path: {response}"
    );

    // 2. A duplicate `cursor` query key: a duplicate pair is not the exact
    //    canonical form (a malformed URI, not a cursor problem).
    let uri = format!("{catalog_uri}?cursor=abc&cursor=def");
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a duplicate cursor key is INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["uri"],
        json!(uri),
        "the malformed-URI error carries the offending URI: {response}"
    );

    // 3. A wrong-operation token: well-formed, but bound to another operation.
    let token = hand_built_catalog_token("search", SNAPSHOT_ID, 0);
    let uri = format!(
        "{catalog_uri}?cursor={}",
        percent_encode_cursor_token(&token)
    );
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a wrong-operation cursor is INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["field"],
        json!("operation"),
        "the wrong-operation error names the bound field: {response}"
    );

    // 4. A wrong-snapshot token: well-formed, but bound to another snapshot.
    let token = hand_built_catalog_token("catalog", "other-snapshot", 0);
    let uri = format!(
        "{catalog_uri}?cursor={}",
        percent_encode_cursor_token(&token)
    );
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a wrong-snapshot cursor is INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["field"],
        json!("snapshot"),
        "the wrong-snapshot error names the bound field: {response}"
    );

    // 5. A foreign-snapshot URI: the snapshot binding is checked before any
    //    cursor parsing, so it is a snapshot mismatch, never a cursor problem.
    let uri = "rust-docs://snapshots/other-snapshot/commands".to_string();
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a foreign-snapshot URI is INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["uri"],
        json!(uri),
        "the foreign-snapshot error carries the offending URI: {response}"
    );

    // 6. An over-cap URI: over the 4096-byte identifier cap, the boundary
    //    rejects it before the URI is parsed or echoed in full.
    let big = "A".repeat(MAX_IDENTIFIER_BYTES);
    let uri = format!("{catalog_uri}?cursor={big}");
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "an over-cap command-catalog URI is INVALID_PARAMS",
    );

    // 7. A compact-form continuation bound to another operation (issue #206):
    //    the compact token carries its own operation binding, so a foreign one
    //    is a typed mismatch naming the bound field — never silently
    //    reinterpreted as the full form.
    let token = hand_built_compact_catalog_token("search", 0);
    let uri = format!(
        "{catalog_uri}?cursor={}",
        percent_encode_cursor_token(&token)
    );
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a compact wrong-operation cursor is INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["field"],
        json!("operation"),
        "the compact wrong-operation error names the bound field: {response}"
    );

    // The session is still healthy: a valid page reads after every rejection.
    let response = client.read_resource(&catalog_uri).await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid command-catalog page still reads after the rejections: {response}"
    );
    let bytes = serialized_frame_bytes(&response);
    assert!(
        bytes <= MAX_RESPONSE_BYTES,
        "the valid page frame must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
         but was {bytes} bytes"
    );

    client.close_and_wait_clean().await;
}

/// #200 F-1: a crafted command-catalog URI carrying raw control characters
/// inside the `?cursor=` value — the review's attack shape, a well-formed
/// cursor plus trailing raw TAB/LF/CR — used to parse and be echoed, and each
/// such character expands to up to six bytes under JSON escaping, so the
/// envelope arithmetic's "echoed-URI escaping is a no-op" claim was unsound
/// in principle. The parser's charset gate now rejects every such URI as a
/// typed malformed-URI error: the complete frame stays under the cap at the
/// identifier-cap boundary and mid-cursor, and the session stays healthy. A
/// trailing raw space is escaping-neutral (JSON escaping is a no-op for it),
/// but issue #206's raw-value gate now rejects it as an invalid cursor
/// encoding: a bounded `INVALID_PARAMS` naming the offending URI, so the
/// server never accepts a continuation link its own grammar would not
/// reproduce.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_page_control_character_uris_are_bounded_rejections_over_stdio() {
    let mut client = Client::new().await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");
    let token = hand_built_catalog_token("catalog", SNAPSHOT_ID, 0);

    // 1–3. The attack shape: a well-formed cursor plus 512 trailing raw
    //      control characters, for each of the three JSON whitespace controls.
    //      Each must be a bounded INVALID_PARAMS naming the typed path.
    for (filler, name) in [("\t", "TAB"), ("\n", "LF"), ("\r", "CR")] {
        let uri = format!(
            "{catalog_uri}?cursor={}{}",
            percent_encode_cursor_token(&token),
            filler.repeat(512)
        );
        let response = client.read_resource(&uri).await;
        assert_bounded_error(
            &response,
            -32602,
            &format!("a cursor with 512 trailing raw {name}s is a bounded INVALID_PARAMS"),
        );
        assert_eq!(
            response["error"]["data"]["uri"],
            json!(uri),
            "the control-character rejection echoes the offending URI: {response}"
        );
    }

    // 4. Max effort: pad raw TABs so the complete URI lands exactly on the
    //    4096-byte identifier cap — the largest echo the boundary permits.
    let prefix = format!(
        "{catalog_uri}?cursor={}",
        percent_encode_cursor_token(&token)
    );
    let pad = MAX_IDENTIFIER_BYTES
        .checked_sub(prefix.len())
        .expect("the well-formed prefix is under the identifier cap");
    let uri = format!("{prefix}{}", "\t".repeat(pad));
    assert_eq!(
        uri.len(),
        MAX_IDENTIFIER_BYTES,
        "the crafted URI sits exactly at the cap boundary"
    );
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a max-effort control-character URI is a bounded INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["uri"],
        json!(uri),
        "the max-effort rejection echoes the offending URI: {response}"
    );

    // 5. A trailing raw space (issue #206): escaping-neutral, but the
    //    raw-value gate rejects it before any percent decoding — a bounded
    //    INVALID_PARAMS naming the offending URI, not a successful read of a
    //    link the same build would not reproduce.
    let uri = format!("{prefix} ");
    let response = client.read_resource(&uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a cursor with a trailing raw space is a bounded INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["uri"],
        json!(uri),
        "the trailing-space rejection echoes the offending URI: {response}"
    );

    // The session is still healthy: a valid page reads after every rejection.
    let response = client.read_resource(&catalog_uri).await;
    assert_eq!(
        response.get("error"),
        None,
        "a valid command-catalog page still reads after the rejections: {response}"
    );
    let bytes = serialized_frame_bytes(&response);
    assert!(
        bytes <= MAX_RESPONSE_BYTES,
        "the valid page frame must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
         but was {bytes} bytes"
    );

    client.close_and_wait_clean().await;
}

// ---------------------------------------------------------------------------
// Issue #206: the raw-value gate and the compact continuation, over the wire.
//
// The cursor query value must be supported URI encoding before percent
// decoding: a raw ASCII space or a raw tab inside the value is a bounded
// `INVALID_PARAMS` naming the offending URI — the grammar the server
// reproduces when it mints a continuation, so a link a client could not
// reproduce verbatim is never accepted. A server-issued compact continuation
// still returns the right next page, and the same session reads it after each
// invalid request.
// ---------------------------------------------------------------------------

/// #206 (AC2): a raw ASCII space and a raw tab in the cursor query each return
/// a bounded `INVALID_PARAMS` naming the offending URI; a server-issued
/// continuation still returns the right next page, and the same session can
/// read it after the invalid requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_space_and_tab_cursors_are_rejected_and_the_continuation_still_reads() {
    let mut client = Client::new().await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");

    // 1. The base page is truncated against the bundled corpus, so the server
    //    mints a real compact continuation: take the advertised
    //    `next_page_uri` and the raw token it percent-encodes.
    let base = client.read_resource(&catalog_uri).await;
    let base_payload = resource_text_payload(&base, "the base command-catalog page");
    assert_eq!(
        base_payload["truncated"],
        json!(true),
        "the bundled corpus splits at the default limit, so the base page is truncated"
    );
    let next_uri = base_payload["next_page_uri"]
        .as_str()
        .expect("the truncated page advertises its concrete continuation URI");
    let raw_token = base_payload["next_cursor"]
        .as_str()
        .expect("the truncated page also carries the raw cursor token");
    assert!(
        next_uri.starts_with(&format!("{catalog_uri}?cursor=")),
        "the continuation is the catalog URI carrying the percent-encoded \
         token, got {next_uri}"
    );
    assert!(
        next_uri.len() <= MAX_IDENTIFIER_BYTES,
        "the advertised continuation stays within the identifier cap: {} bytes",
        next_uri.len()
    );

    // The ground truth the right next page must match: the full ordered
    // inventory `list_sources` advertises, and the base page's own keys.
    let list = client.call_tool("list_sources", json!({})).await;
    assert_eq!(list.get("error"), None, "list_sources must succeed: {list}");
    let inventory: Vec<String> = list["result"]["structuredContent"]["commands"]
        .as_array()
        .expect("list_sources carries the command keys")
        .iter()
        .filter_map(|key| key.as_str().map(str::to_string))
        .collect();
    let base_keys: Vec<String> = base_payload["commands"]
        .as_array()
        .expect("the base page carries command entries")
        .iter()
        .filter_map(|entry| entry["key"].as_str().map(str::to_string))
        .collect();
    assert!(
        base_keys.len() < inventory.len(),
        "the base page is a strict prefix of the inventory: {} of {} keys",
        base_keys.len(),
        inventory.len()
    );

    // 2. A raw ASCII space inside the cursor query: the value is otherwise a
    //    valid encoding of a valid server-issued token — the only defect is
    //    the raw character — so the value gate must reject it, bounded and
    //    naming the offending URI.
    let encoded = percent_encode_cursor_token(raw_token);
    let space_uri = format!(
        "{catalog_uri}?cursor={}",
        encoded.replacen("rmcp-cursor", "rmcp cursor", 1)
    );
    let response = client.read_resource(&space_uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a raw space in the cursor query is a bounded INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["uri"],
        json!(space_uri),
        "the raw-space rejection echoes the offending URI: {response}"
    );

    // 3. A raw tab inside the cursor query: same shape, same rejection.
    let tab_uri = format!(
        "{catalog_uri}?cursor={}",
        encoded.replacen("rmcp-cursor", "rmcp\tcursor", 1)
    );
    let response = client.read_resource(&tab_uri).await;
    assert_bounded_error(
        &response,
        -32602,
        "a raw tab in the cursor query is a bounded INVALID_PARAMS",
    );
    assert_eq!(
        response["error"]["data"]["uri"],
        json!(tab_uri),
        "the raw-tab rejection echoes the offending URI: {response}"
    );

    // 4. The same session still reads the server-issued continuation: it
    //    returns the right next page, resuming immediately after the base page
    //    in catalog order — after both invalid requests, on one session.
    let resumed = client.read_resource(next_uri).await;
    let resumed_payload = resource_text_payload(&resumed, "the server-issued continuation");
    let resumed_first_key = resumed_payload["commands"]
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(|entry| entry["key"].as_str())
        .expect("the resumed page carries entries");
    assert_eq!(
        resumed_first_key,
        inventory.get(base_keys.len()).cloned().unwrap_or_default(),
        "the continuation resumes immediately after the base page"
    );

    client.close_and_wait_clean().await;
}

// ---------------------------------------------------------------------------
// Issue #201: the root catalog resource is bounded on the wire.
//
// The root catalog page assembles full command entries, and the wire frame
// carries the view's *escaped* JSON as `contents[].text` — so the frame's
// size is driven by the escaped payload, not the raw one. These tests spawn
// the real server against a local snapshot fixture whose command purposes are
// wide enough to exercise the failure modes the issue reports: an oversized
// frame when the escaped payload slips past an unescaped-byte backstop, and
// a terminal rejection when a shorter page would still allow discovery.
//
// The fixtures derive from the committed bundled snapshot with *only* each
// command's `purpose` rewritten, so every section, cross-reference, and the
// snapshot identity the loader's gates check stay intact: the child's
// local-snapshot loader re-parses and re-validates the file and prefers it
// over the embedded bundle.
// ---------------------------------------------------------------------------

/// The committed bundled snapshot the wide-purpose fixtures derive from.
fn bundled_snapshot_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/bundled/snapshot.json")
}

/// Derive the bundled snapshot by rewriting *every* command's `purpose` to
/// `purpose`, and write it as the local published snapshot
/// (`<data_dir>/corpus/manifest.json`) that `serve --data-dir <data_dir>`
/// loads in preference to the embedded bundle.
///
/// Rewriting `purpose` cannot break the loader's gates: the completeness
/// validation only checks that every command's `upstream_sections` resolve to
/// a section the snapshot carries (untouched here), and the on-disk size
/// bound has ample headroom. The returned keys are the catalog order the
/// served inventory follows.
fn write_wide_purpose_snapshot(data_dir: &std::path::Path, purpose: &str) -> Vec<String> {
    let raw = std::fs::read(bundled_snapshot_path()).expect("read the bundled snapshot fixture");
    let mut manifest: Value =
        serde_json::from_slice(&raw).expect("parse the bundled snapshot fixture");
    let commands = manifest["commands"]
        .as_array_mut()
        .expect("the bundled snapshot carries a commands array");
    let mut keys = Vec::with_capacity(commands.len());
    for command in commands.iter_mut() {
        keys.push(
            command["key"]
                .as_str()
                .expect("every bundled command carries its key")
                .to_string(),
        );
        command["purpose"] = json!(purpose);
    }
    let corpus_dir = data_dir.join("corpus");
    std::fs::create_dir_all(&corpus_dir).expect("create the fixture corpus directory");
    let bytes = serde_json::to_vec(&manifest).expect("serialise the wide-purpose fixture");
    std::fs::write(corpus_dir.join("manifest.json"), bytes)
        .expect("write the wide-purpose snapshot fixture");
    keys
}

/// A 3,700-character purpose with a quote/backslash-dense mix: 30% double
/// quotes, 10% backslashes, 60% plain `x`. Every quote and backslash costs
/// four bytes on the wire (a JSON escape, then the string re-escape
/// `contents[].text` carries), so the escaped payload runs well over twice
/// the raw one — exactly the shape that slipped past an unescaped-byte
/// backstop and produced an oversized frame.
fn quote_dense_purpose() -> String {
    quote_dense_string(3_700)
}

/// An escape-dense string of `raw_len` raw characters: per 10 raw characters,
/// three double quotes, one backslash, and six plain `x`. Each quote and
/// backslash grows under JSON escaping (two wire bytes each), so the
/// serialized size runs ahead of the raw character count — the exact growth
/// issue #205's frame budget must account for when the request id itself is
/// escape-dense.
fn quote_dense_string(raw_len: usize) -> String {
    let mut s = String::with_capacity(raw_len);
    for i in 0..raw_len {
        s.push(match i % 10 {
            0..=2 => '"',
            3 => '\\',
            _ => 'x',
        });
    }
    s
}

/// The exact wire size a string request id contributes to a JSON-RPC frame:
/// the standard JSON escaping of the raw characters, enclosing quotes
/// included. This is what the SDK's codec echoes into every response frame,
/// and what issue #205's frame budgets must reserve.
fn string_id_wire_bytes(id: &str) -> usize {
    serde_json::to_string(id)
        .expect("a string serializes infallibly")
        .len()
}

/// Follow the catalog's continuation stream from `start_uri`, reading only
/// the URIs each page returns, and collect every page's command keys in page
/// order. Every frame is asserted to stay under the response cap, no page
/// URI may repeat (a continuation must always advance), and the walk must
/// terminate within a bounded page count. When `id` is `Some`, every page is
/// read with that explicit request id — and each frame's *raw wire bytes*
/// (trailing newline included) are additionally asserted to stay under the
/// cap, the measurement issue #205 requires. Returns the walked keys and the
/// number of pages visited.
async fn walk_catalog_continuations(
    client: &mut Client,
    start_uri: &str,
    id: Option<&Value>,
) -> (Vec<String>, usize) {
    let mut walked: Vec<String> = Vec::new();
    let mut visited_uris: Vec<String> = Vec::new();
    let mut pages = 0usize;
    let mut next_uri = Some(start_uri.to_string());
    while let Some(uri) = next_uri {
        assert!(
            !visited_uris.contains(&uri),
            "the walk repeats a page URI ({uri}); a continuation must always advance"
        );
        visited_uris.push(uri.clone());
        let response = match id {
            Some(id) => client.read_resource_with_id(&uri, id).await,
            None => client.read_resource(&uri).await,
        };
        assert_eq!(
            response.get("error"),
            None,
            "the page at {uri} must read: {response}"
        );
        let bytes = serialized_frame_bytes(&response);
        assert!(
            bytes <= MAX_RESPONSE_BYTES,
            "the page frame at {uri} must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
             but was {bytes} bytes"
        );
        if id.is_some() {
            // Issue #205: with an explicit id the frame's *wire* bytes — the
            // raw line the server wrote, newline included — are the number the
            // cap bounds, so assert them too, not just the re-serialized form.
            let wire = client.last_frame_bytes();
            assert!(
                wire <= MAX_RESPONSE_BYTES,
                "the page frame at {uri} must stay under the {MAX_RESPONSE_BYTES}-byte \
                 cap on the wire, but was {wire} bytes"
            );
        }
        let payload = resource_text_payload(&response, &format!("the page at {uri}"));
        let entries = payload["commands"]
            .as_array()
            .expect("every page carries its command entries");
        for entry in entries {
            walked.push(
                entry["key"]
                    .as_str()
                    .expect("every entry carries its key")
                    .to_string(),
            );
        }
        pages += 1;
        next_uri = if payload["truncated"]
            .as_bool()
            .expect("every page carries its truncation flag")
        {
            match payload["next_page_uri"].as_str() {
                Some(uri) => Some(uri.to_string()),
                None => {
                    panic!("a truncated page carries the concrete continuation URI: {payload}")
                }
            }
        } else {
            None
        };
        assert!(
            pages <= 64,
            "the walk must terminate within a bounded page count"
        );
    }
    (walked, pages)
}

/// #201: a plain-wide fixture (every purpose 6,500 characters) trims the root
/// catalog page to the largest prefix that fits the frame budget: the frame
/// stays under the 32 KiB cap, the shortened page keeps the snapshot/source
/// metadata and working resource links, and following only the returned
/// continuation URIs reproduces the full ordered inventory — no skips, no
/// duplicates, no repeats.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wide_plain_purposes_trim_the_root_page_and_the_walk_is_lossless() {
    let data_dir = fresh_data_dir();
    let fixture_keys = write_wide_purpose_snapshot(&data_dir, &"x".repeat(6_500));
    let mut client = Client::with_data_dir(&data_dir).await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");

    // ---- The root catalog: bounded, successful, and trimmed. ----------------
    let root = client.read_resource(CATALOG_URI).await;
    assert_eq!(
        root.get("error"),
        None,
        "the root catalog must read: {root}"
    );
    let root_bytes = serialized_frame_bytes(&root);
    assert!(
        root_bytes <= MAX_RESPONSE_BYTES,
        "the root catalog frame must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
         but was {root_bytes} bytes"
    );
    let payload = resource_text_payload(&root, "the root catalog");
    assert_eq!(
        payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the trimmed root page keeps the snapshot identity"
    );
    assert!(
        payload["sources"].as_array().is_some_and(|s| !s.is_empty()),
        "the trimmed root page keeps the per-source status rows: {payload}"
    );
    let resource_uris = payload["resource_uris"]
        .as_array()
        .expect("the trimmed root page advertises concrete resource URIs");
    assert_eq!(
        resource_uris[0],
        json!(catalog_uri),
        "the root page's first concrete resource URI is the command-catalog page URI"
    );
    let root_keys: Vec<String> = payload["commands"]
        .as_array()
        .expect("the root page carries its command entries")
        .iter()
        .filter_map(|entry| entry["key"].as_str().map(str::to_string))
        .collect();
    assert!(
        !root_keys.is_empty(),
        "the trimmed root page still carries its first page of entries"
    );
    assert!(
        root_keys.len() < fixture_keys.len(),
        "the wide entries must force a trim: the root page emitted {} of {} keys",
        root_keys.len(),
        fixture_keys.len()
    );
    // Keys follow the trimmed page, so it carries both continuation forms.
    assert_eq!(
        payload["truncated"],
        json!(true),
        "keys follow the trimmed root page, so it is truncated"
    );
    let root_next_uri = payload["next_page_uri"]
        .as_str()
        .expect("a truncated root page advertises the concrete next-page URI");
    assert!(
        root_next_uri.starts_with(&format!("{catalog_uri}?cursor=")),
        "the root continuation is the command-catalog URI carrying the \
         percent-encoded token, got {root_next_uri}"
    );
    assert!(
        payload["next_cursor"].is_string(),
        "the truncated root page also carries the raw cursor token"
    );

    // ---- The walk reproduces the full ordered inventory. --------------------
    let (walked, pages) = walk_catalog_continuations(&mut client, CATALOG_URI, None).await;
    assert!(
        pages >= 2,
        "the wide fixture must split into at least two pages, got {pages}"
    );
    assert_eq!(
        walked, fixture_keys,
        "following only the returned continuation URIs concatenates to the \
         fixture's full inventory in catalog order — no gaps, no duplicates, \
         no repeats"
    );
    assert_eq!(
        &walked[..root_keys.len()],
        root_keys.as_slice(),
        "the root page is the walk's prefix"
    );

    client.close_and_wait_clean().await;
}

/// #201: a quote/backslash-dense fixture is measured on its *escaped*
/// payload — the exact bytes `contents[].text` carries — so the root frame
/// stays under the 32 KiB cap even though the raw payload would fit: the
/// escaped text is what the wire carries, and the frame bound is the wire
/// bound. The shortened page keeps its metadata and links, and the
/// continuation walk is lossless exactly as for the plain-wide fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_dense_purposes_keep_the_root_frame_under_the_cap() {
    let data_dir = fresh_data_dir();
    let fixture_keys = write_wide_purpose_snapshot(&data_dir, &quote_dense_purpose());
    let mut client = Client::with_data_dir(&data_dir).await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");

    let root = client.read_resource(CATALOG_URI).await;
    assert_eq!(
        root.get("error"),
        None,
        "the root catalog must read: {root}"
    );
    let root_bytes = serialized_frame_bytes(&root);
    assert!(
        root_bytes <= MAX_RESPONSE_BYTES,
        "the quote-dense root frame must stay under the {MAX_RESPONSE_BYTES}-byte \
         cap — the escaped payload, not the raw one, is what the wire carries — \
         but was {root_bytes} bytes"
    );
    let payload = resource_text_payload(&root, "the root catalog");
    assert_eq!(
        payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the shortened page keeps the snapshot identity"
    );
    assert!(
        payload["sources"].as_array().is_some_and(|s| !s.is_empty()),
        "the shortened page keeps the per-source status rows: {payload}"
    );
    let resource_uris = payload["resource_uris"]
        .as_array()
        .expect("the shortened root page advertises concrete resource URIs");
    assert_eq!(
        resource_uris[0],
        json!(catalog_uri),
        "the root page's first concrete resource URI is the command-catalog page URI"
    );
    let entries = payload["commands"]
        .as_array()
        .expect("the root page carries its command entries");
    assert!(
        !entries.is_empty(),
        "the shortened root page still carries its first page of entries"
    );
    // The fixture is active: the served purposes are the quote-dense ones, so
    // the escaped expansion — the bug's actual mechanism — is on the wire.
    assert!(
        entries.iter().any(|entry| entry["purpose"]
            .as_str()
            .is_some_and(|served| served.contains('"') && served.contains('\\'))),
        "the served purposes are the quote-dense fixture's: {entries:?}"
    );
    assert_eq!(
        payload["truncated"],
        json!(true),
        "the wide entries force a trim, so the page is truncated"
    );
    assert!(
        payload["next_page_uri"].is_string(),
        "the trimmed page advertises its continuation URI"
    );

    // The continuation walk is lossless, exactly as for the plain-wide
    // fixture: only the returned continuation URIs are followed.
    let (walked, _pages) = walk_catalog_continuations(&mut client, CATALOG_URI, None).await;
    assert_eq!(
        walked, fixture_keys,
        "following only the returned continuation URIs reproduces the fixture's \
         full ordered inventory — no gaps, no duplicates, no repeats"
    );

    client.close_and_wait_clean().await;
}

/// #201: an entry too large for any page yields a metadata-only root page —
/// a bounded SUCCESS that keeps discovery usable (snapshot identity, sources,
/// the concrete command-catalog URI, and a continuation) — and the dedicated
/// surface's bounded `EntryTooLarge` rejection names the unpageable entry.
/// The session stays healthy afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpageable_entry_yields_a_metadata_only_root_and_a_bounded_read() {
    let data_dir = fresh_data_dir();
    let fixture_keys = write_wide_purpose_snapshot(&data_dir, &"x".repeat(40_000));
    let mut client = Client::with_data_dir(&data_dir).await;
    let catalog_uri = format!("rust-docs://snapshots/{SNAPSHOT_ID}/commands");

    // ---- The root page: metadata-only, bounded, successful. -----------------
    let root = client.read_resource(CATALOG_URI).await;
    assert_eq!(
        root.get("error"),
        None,
        "the metadata-only root page must succeed, not reject: {root}"
    );
    let root_bytes = serialized_frame_bytes(&root);
    assert!(
        root_bytes <= MAX_RESPONSE_BYTES,
        "the metadata-only root frame must stay under the {MAX_RESPONSE_BYTES}-byte \
         cap, but was {root_bytes} bytes"
    );
    let payload = resource_text_payload(&root, "the root catalog");
    assert_eq!(
        payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the metadata-only page keeps the snapshot identity"
    );
    assert!(
        payload["commands"].as_array().is_some_and(|c| c.is_empty()),
        "no entry can fit a page, so the root page carries no entries: {payload}"
    );
    assert_eq!(
        payload["resource_uris"],
        json!([catalog_uri]),
        "with no entries emitted, the only concrete resource identity is the \
         command-catalog page URI"
    );
    assert!(
        payload["sources"].as_array().is_some_and(|s| !s.is_empty()),
        "the metadata-only page keeps the per-source status rows: {payload}"
    );
    assert_eq!(
        payload["truncated"],
        json!(true),
        "keys follow the empty page, so it is truncated"
    );
    let next_page_uri = payload["next_page_uri"]
        .as_str()
        .expect("the truncated metadata-only page advertises its continuation URI");
    assert!(
        next_page_uri.starts_with(&format!("{catalog_uri}?cursor=")),
        "the continuation is the command-catalog URI carrying the percent-encoded \
         token, got {next_page_uri}"
    );
    assert!(
        payload["next_cursor"].is_string(),
        "the truncated page also carries the raw cursor token"
    );

    // ---- The dedicated surface: a bounded, typed rejection. -----------------
    let page = client.read_resource(next_page_uri).await;
    assert_bounded_error(
        &page,
        -32603,
        "the unpageable entry is a bounded INTERNAL_ERROR",
    );
    assert_eq!(
        page["error"]["data"]["key"],
        json!(fixture_keys[0]),
        "the rejection names the unpageable entry's key: {page}"
    );
    assert!(
        page["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("exceeds the single-page payload budget")),
        "the rejection message names the bounded condition: {page}"
    );

    // ---- The session is still healthy. --------------------------------------
    let again = client.read_resource(CATALOG_URI).await;
    assert_eq!(
        again.get("error"),
        None,
        "the metadata-only root page still reads after the rejection: {again}"
    );
    assert!(
        serialized_frame_bytes(&again) <= MAX_RESPONSE_BYTES,
        "the re-read root frame stays under the {MAX_RESPONSE_BYTES}-byte cap"
    );

    client.close_and_wait_clean().await;
}

// ---------------------------------------------------------------------------
// [P2][MCP] #205 — serialized JSON-RPC request ids in the catalog frame budgets.
//
// The SDK's codec echoes the request id into *every* response frame, so a long
// or escape-dense string id inflates the serialized frame even when the trimmed
// inner payload fits a fixed envelope. The fix measures the id's exact wire
// bytes and subtracts them from the payload budgets; an id too large for any
// compliant reply is refused transport-side without ever being serialized.
// These tests drive the real spawned `serve` binary and measure the *raw wire
// bytes* of each frame — the number the 32 KiB cap actually bounds.
// ---------------------------------------------------------------------------

/// #205 (AC1): a 6,000-byte string request id — 6,002 wire bytes — fits the
/// frame-floor gate (6,002 + 4,352 ≤ 32,768), so the wide catalog is still
/// served, but every frame's payload budget must reserve the id's exact wire
/// bytes: the root page and the dedicated command page both come back as
/// complete, correctly correlated frames whose raw wire bytes stay under the
/// 32 KiB cap, and the trimmed pages' continuations walk losslessly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_string_request_id_keeps_catalog_frames_within_the_cap() {
    let data_dir = fresh_data_dir();
    // The issue's repro fixture: ~4.8 KiB purposes, so the wide corpus forces
    // a trim under any id budget.
    let fixture_keys = write_wide_purpose_snapshot(&data_dir, &"x".repeat(4_800));
    let mut client = Client::with_data_dir(&data_dir).await;

    // A 6,000-byte string id: 6,002 wire bytes (the two enclosing quotes),
    // the exact size the issue reports slipping past a fixed envelope.
    let id_raw = "i".repeat(6_000);
    assert_eq!(
        string_id_wire_bytes(&id_raw),
        6_002,
        "the test id's serialized form is the size the issue reports"
    );
    let id = json!(id_raw);

    // ---- The root catalog: bounded, successful, correlated, trimmed. --------
    let root = client.read_resource_with_id(CATALOG_URI, &id).await;
    assert_eq!(
        root.get("error"),
        None,
        "the root catalog must read: {root}"
    );
    assert_eq!(
        root.get("id"),
        Some(&id),
        "the root frame echoes the request's original 6,000-byte id verbatim"
    );
    let root_wire = client.last_frame_bytes();
    assert!(
        root_wire <= MAX_RESPONSE_BYTES,
        "the root catalog frame — measured on the wire, the raw bytes the server \
         wrote — must stay under the {MAX_RESPONSE_BYTES}-byte cap, but was \
         {root_wire} bytes"
    );
    let payload = resource_text_payload(&root, "the root catalog");
    assert_eq!(
        payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the trimmed root page keeps the snapshot identity"
    );
    assert!(
        payload["sources"].as_array().is_some_and(|s| !s.is_empty()),
        "the trimmed root page keeps the per-source status rows: {payload}"
    );
    let root_keys: Vec<String> = payload["commands"]
        .as_array()
        .expect("the root page carries its command entries")
        .iter()
        .filter_map(|entry| entry["key"].as_str().map(str::to_string))
        .collect();
    assert!(
        !root_keys.is_empty(),
        "the trimmed root page still carries its first page of entries"
    );
    assert!(
        root_keys.len() < fixture_keys.len(),
        "the wide entries plus the id's wire bytes must force a trim: the root \
         page emitted {} of {} keys",
        root_keys.len(),
        fixture_keys.len()
    );
    assert_eq!(
        payload["truncated"],
        json!(true),
        "the id's wire bytes leave the full page unfittable, so it is truncated"
    );
    let root_next_uri = payload["next_page_uri"]
        .as_str()
        .expect("a truncated root page advertises its continuation URI");

    // ---- The dedicated command page: bounded under the same id. -------------
    let page = client.read_resource_with_id(root_next_uri, &id).await;
    assert_eq!(
        page.get("error"),
        None,
        "the command page must read: {page}"
    );
    assert_eq!(
        page.get("id"),
        Some(&id),
        "the command-page frame echoes the id verbatim"
    );
    let page_wire = client.last_frame_bytes();
    assert!(
        page_wire <= MAX_RESPONSE_BYTES,
        "the command-page frame must stay under the {MAX_RESPONSE_BYTES}-byte cap, \
         but was {page_wire} bytes"
    );

    // ---- The continuation walk is lossless under the same id. ---------------
    let (walked, pages) = walk_catalog_continuations(&mut client, CATALOG_URI, Some(&id)).await;
    assert!(
        pages >= 2,
        "the wide fixture must split into at least two pages, got {pages}"
    );
    assert_eq!(
        walked, fixture_keys,
        "following only the returned continuation URIs with the long id \
         concatenates to the fixture's full ordered inventory — no skips, no \
         duplicates, no repeats"
    );
    assert_eq!(
        &walked[..root_keys.len()],
        root_keys.as_slice(),
        "the root page is the walk's prefix"
    );

    client.close_and_wait_clean().await;
}

/// #205 (AC2): an id that grows under JSON escaping still fits the gate — a
/// 4,300-character quote/backslash-dense id serializes to 6,022 wire bytes —
/// so the default fixture's root page is trimmed to a compliant, correctly
/// correlated frame whose *wire* bytes (not the re-serialized parsed response)
/// stay under the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_dense_request_id_within_the_gate_trims_to_a_compliant_frame() {
    let mut client = Client::new().await;

    // The escape-dense pattern at 4,300 raw characters: 6,022 wire bytes.
    // 6,022 + 4,352 = 10,374 ≤ 32,768, so the gate passes — but the id's wire
    // bytes are far too large for a fixed envelope to ignore.
    let id_raw = quote_dense_string(4_300);
    assert_eq!(
        string_id_wire_bytes(&id_raw),
        6_022,
        "the escape-dense test id serializes to the size the arithmetic predicts"
    );
    let id = json!(id_raw);

    let root = client.read_resource_with_id(CATALOG_URI, &id).await;
    assert_eq!(
        root.get("error"),
        None,
        "the root catalog must read: {root}"
    );
    assert_eq!(
        root.get("id"),
        Some(&id),
        "the frame echoes the escape-dense id verbatim — escaping it differently \
         would break correlation"
    );
    let root_wire = client.last_frame_bytes();
    assert!(
        root_wire <= MAX_RESPONSE_BYTES,
        "the root frame's raw wire bytes must stay under the {MAX_RESPONSE_BYTES}-byte \
         cap — the id's escaped size is what the budget reserved — but was \
         {root_wire} bytes"
    );
    let payload = resource_text_payload(&root, "the root catalog");
    assert_eq!(
        payload["snapshot_id"],
        json!(SNAPSHOT_ID),
        "the trimmed page keeps the snapshot identity"
    );
    assert!(
        payload["sources"].as_array().is_some_and(|s| !s.is_empty()),
        "the trimmed page keeps the per-source status rows: {payload}"
    );
    assert_eq!(
        payload["truncated"],
        json!(true),
        "the id's wire bytes must force a meaningful trim on the default fixture"
    );
    assert!(
        payload["next_page_uri"].is_string(),
        "the trimmed page advertises its continuation URI"
    );
    assert!(
        payload["next_cursor"].is_string(),
        "the trimmed page also carries the raw cursor token"
    );

    client.close_and_wait_clean().await;
}

/// #205 (AC2): an id whose wire bytes leave less than the frame floor — a
/// 20,300-character escape-dense id serializes to 28,422 wire bytes, six past
/// the 28,416 boundary — cannot yield a compliant frame at all. The server
/// must refuse it transport-side: no response frame of any kind is serialized
/// onto stdout (the oversized id is never echoed), the transport closes, and
/// the process exits cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_escaped_request_id_is_refused_without_touching_the_wire() {
    let mut client = Client::new().await;

    // 28,422 wire bytes + the 4,352-byte floor = 32,774 > 32,768: past the
    // gate, no payload can rescue the frame.
    let id_raw = quote_dense_string(20_300);
    assert_eq!(
        string_id_wire_bytes(&id_raw),
        28_422,
        "the refusal test id serializes six bytes past the gate boundary"
    );
    let id = json!(id_raw);

    // The request goes out; the server must not answer it — not with a result,
    // not with an error frame. stdout closes with no frame at all.
    client
        .request_expect_disconnect("resources/read", &json!({ "uri": CATALOG_URI }), &id)
        .await;

    // The refusal ends the session cleanly: a successful self-exit, no orphan.
    client.wait_clean_exit().await;
}

/// #205 (AC3): an ordinary short string id changes nothing about the walk: the
/// full ordered catalog is still traversed page by page with that id echoed on
/// every frame — no skips, no duplicates, no repeated pages. (The numeric-id
/// client's unchanged behavior is proven by the pre-existing #201 walks.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_string_request_ids_walk_the_full_ordered_catalog() {
    let data_dir = fresh_data_dir();
    let fixture_keys = write_wide_purpose_snapshot(&data_dir, &"x".repeat(4_800));
    let mut client = Client::with_data_dir(&data_dir).await;

    let id = json!("walk-alice");
    let (walked, pages) = walk_catalog_continuations(&mut client, CATALOG_URI, Some(&id)).await;
    assert!(
        pages >= 2,
        "the wide fixture must split into at least two pages, got {pages}"
    );
    assert_eq!(
        walked, fixture_keys,
        "an ordinary string id still walks the snapshot file's full ordered \
         inventory — no skips, no duplicates, no repeats"
    );

    client.close_and_wait_clean().await;
}

// ---------------------------------------------------------------------------
// [P2][MCP] #209 — the 32 KiB cap on successful tool replies.
//
// The per-tool seams bound the structured payload and the text rendering
// *separately*, but one success frame carries both representations plus the
// echoed request id, the JSON-RPC envelope, and the stdio framing newline. The
// issue measured a successful `rustfmt` guidance reply at 34,487 raw wire bytes
// with a long string request id (22,486 with a small numeric id) — over the
// 32,768-byte cap. The dispatch-seam success-frame gate measures the complete
// serialized frame. Guidance fits a page to that budget; genuinely unpageable
// responses produce bounded errors. These tests drive the real spawned `serve`
// binary and measure the *raw wire bytes* of each frame.
// ---------------------------------------------------------------------------

/// The exact fixed bytes the JSON-RPC response envelope contributes to a
/// successful `tools/call` frame beyond the echoed id and the serialized
/// `result` object: `{"jsonrpc":"2.0","id":` (22) + `,"result":` (10) + `}`
/// (1) + the framing newline (1). The success-frame gate owns this constant;
/// the identity assertion below pins it against the real wire, so an SDK
/// serialization change fails a check instead of silently under-counting.
const SUCCESS_FRAME_ENVELOPE_BYTES: usize = 22 + 10 + 1 + 1;

/// #209 (AC1/AC3): the measured `rustfmt` guidance case, on the wire, for both
/// id shapes. The numeric-id reply succeeds with both content representations
/// in one frame under the cap, and its raw wire size decomposes exactly into
/// the envelope constant plus the id's and result's wire bytes. A long string
/// id leaves less room, so the server returns a shorter, correctly correlated
/// page without breaking its continuation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guidance_reply_stays_within_the_cap_for_numeric_and_long_string_ids() {
    let mut client = Client::new().await;
    let arguments =
        json!({ "name": "get_command_guidance", "arguments": { "command": "rustfmt" } });

    // ---- The numeric-id success frame: complete, bounded, both forms. ------
    let success = client
        .request_with_id("tools/call", &arguments, &json!(1))
        .await;
    assert_eq!(
        success.get("error"),
        None,
        "the measured numeric-id case must succeed, not error: {success}"
    );
    let result = success
        .get("result")
        .expect("the success frame carries a result object");
    assert!(
        result
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| !blocks.is_empty()),
        "the success frame carries its text content blocks: {result}"
    );
    assert!(
        result.get("structuredContent").is_some(),
        "the success frame carries its structured payload in the same frame: {result}"
    );

    let wire = client.last_frame_bytes();
    assert!(
        wire <= MAX_RESPONSE_BYTES,
        "the complete success frame — both content representations, the echoed id, \
         the envelope, and the stdio framing — must stay under the \
         {MAX_RESPONSE_BYTES}-byte cap, but was {wire} bytes"
    );

    // Pin the frame decomposition the gate's envelope constant claims:
    // frame = envelope(34) + id wire bytes + serialized result bytes.
    let result_wire = serialized_frame_bytes(result);
    assert_eq!(
        wire,
        SUCCESS_FRAME_ENVELOPE_BYTES + 1 + result_wire,
        "the raw wire frame must decompose exactly into the envelope constant, the \
         1-byte numeric id, and the serialized result object"
    );

    // The measured case truncates with an explicit continuation cursor; the
    // success path preserves it, and the cursor still resolves on a follow-up
    // call (continuation semantics are intact).
    let payload = &result["structuredContent"];
    let next_cursor = payload["next_cursor"]
        .as_str()
        .expect("the measured guidance page is truncated and advertises its cursor");
    let resumed = client
        .request_with_id(
            "tools/call",
            &json!({
                "name": "get_command_guidance",
                "arguments": { "command": "rustfmt", "cursor": next_cursor },
            }),
            &json!(2),
        )
        .await;
    assert_eq!(
        resumed.get("error"),
        None,
        "the continuation cursor still resolves after the bounded reply: {resumed}"
    );
    assert!(
        client.last_frame_bytes() <= MAX_RESPONSE_BYTES,
        "the continuation frame stays under the cap too"
    );

    // The same call with the original 12,002-wire-byte id now fits by
    // returning an ordered prefix and a cursor for its first unread section.
    let long_id = json!("i".repeat(12_000));
    let compact = client
        .request_with_id("tools/call", &arguments, &long_id)
        .await;
    assert_eq!(compact.get("id"), Some(&long_id));
    assert_eq!(compact.get("error"), None, "{compact}");
    assert!(client.last_frame_bytes() <= MAX_RESPONSE_BYTES);
    let compact_payload = &compact["result"]["structuredContent"];
    let original_sections = payload["sections"].as_array().unwrap();
    let compact_sections = compact_payload["sections"].as_array().unwrap();
    assert!(!compact_sections.is_empty());
    assert!(compact_sections.len() < original_sections.len());
    assert_eq!(
        compact_sections,
        &original_sections[..compact_sections.len()]
    );
    let resume = client
        .call_tool(
            "get_command_guidance",
            json!({
                "command": "rustfmt", "cursor": compact_payload["next_cursor"],
            }),
        )
        .await;
    assert_eq!(resume.get("error"), None, "{resume}");
    assert!(client.last_frame_bytes() <= MAX_RESPONSE_BYTES);
    assert_eq!(
        resume["result"]["structuredContent"]["sections"][0],
        original_sections[compact_sections.len()],
        "continuation resumes at the first unread section"
    );
    client.close_and_wait_clean().await;
}

/// #209 (AC1/AC3): every successful tool reply stays within the cap on the
/// wire — the complete frame, both content representations included — and the
/// ordinary numeric-id requests keep succeeding. The catalog resource and the
/// error-response bounds have their own dedicated #154/#205 regressions; this
/// check pins the *success* path the issue reports as unbounded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_tool_results_stay_within_the_cap() {
    let mut client = Client::new().await;

    // One section id to read: the first section the guidance page resolves.
    let guidance = client
        .request_with_id(
            "tools/call",
            &json!({
                "name": "get_command_guidance",
                "arguments": { "command": "rustfmt" },
            }),
            &json!(1),
        )
        .await;
    let section_id = guidance["result"]["structuredContent"]["sections"][0]["id"]
        .as_str()
        .expect("the guidance page resolves at least one section")
        .to_string();

    let calls = [
        ("list_sources", json!({})),
        ("search_docs", json!({ "query": "build" })),
        ("get_section", json!({ "section_id": section_id })),
        ("get_api_checklist", json!({})),
        ("get_command_guidance", json!({ "command": "rustfmt" })),
    ];
    for (index, (name, arguments)) in calls.iter().enumerate() {
        let response = client
            .request_with_id(
                "tools/call",
                &json!({ "name": name, "arguments": arguments }),
                &json!(10 + index as u64),
            )
            .await;
        assert_eq!(
            response.get("error"),
            None,
            "`{name}` must succeed for the cap check: {response}"
        );
        let wire = client.last_frame_bytes();
        assert!(
            wire <= MAX_RESPONSE_BYTES,
            "the complete `{name}` success frame must stay under the \
             {MAX_RESPONSE_BYTES}-byte cap, but was {wire} bytes"
        );
    }

    client.close_and_wait_clean().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cargo_metadata_guidance_reaches_every_section_within_the_wire_cap() {
    let mut client = Client::new().await;
    for limit in [None, Some(1)] {
        let mut arguments = json!({ "command": "cargo metadata" });
        if let Some(limit) = limit {
            arguments["limit"] = json!(limit);
        }
        let mut walked = Vec::new();
        let mut expected = None;
        let mut json_format_body = None;
        let mut finished = false;
        for page in 1..=64 {
            let response = client
                .request_with_id(
                    "tools/call",
                    &json!({ "name": "get_command_guidance", "arguments": arguments }),
                    &json!(1),
                )
                .await;
            assert_eq!(
                response.get("error"),
                None,
                "limit {limit:?}, page {page}: {response}"
            );
            assert!(client.last_frame_bytes() <= MAX_RESPONSE_BYTES);
            let payload = &response["result"]["structuredContent"];
            let citations = payload["entry"]["upstream_sections"].as_array().unwrap();
            assert_eq!(expected.get_or_insert_with(|| citations.clone()), citations);
            let sections = payload["sections"].as_array().unwrap();
            assert!(!sections.is_empty(), "the continuation must make progress");
            for section in sections {
                if section["id"] == "cargo/commands%2Fcargo-metadata#json-format" {
                    json_format_body = Some(section["body"].as_str().unwrap().to_owned());
                    if limit == Some(1) {
                        // This id still leaves room for the full structured
                        // section, but not a second copy of its body as text.
                        let compact_id = json!("i".repeat(4_000));
                        let compact = client
                            .request_with_id(
                                "tools/call",
                                &json!({ "name": "get_command_guidance", "arguments": arguments }),
                                &compact_id,
                            )
                            .await;
                        assert_eq!(compact["id"], compact_id);
                        assert!(compact.get("error").is_none());
                        assert!(client.last_frame_bytes() <= MAX_RESPONSE_BYTES);
                        assert_eq!(compact["result"]["structuredContent"], *payload);
                        let text = compact["result"]["content"][0]["text"].as_str().unwrap();
                        assert!(text.contains("Full Markdown is in structuredContent"));
                        assert!(text.contains("get_section"));

                        // This id leaves too little room even for one complete
                        // structured section. It must not get a stuck cursor.
                        let long_id = json!("i".repeat(20_000));
                        let refused = client
                            .request_with_id(
                                "tools/call",
                                &json!({ "name": "get_command_guidance", "arguments": arguments }),
                                &long_id,
                            )
                            .await;
                        assert_eq!(refused["id"], long_id);
                        assert_eq!(refused["error"]["code"], -32603);
                        assert_eq!(refused["error"]["data"]["section_id"], section["id"]);
                        let message = refused["error"]["message"].as_str().unwrap();
                        assert!(message.contains("shorter or numeric request id"));
                        assert!(message.contains("get_section"));
                        assert!(client.last_frame_bytes() <= MAX_RESPONSE_BYTES);
                    }
                }
                walked.push(section["id"].clone());
            }
            let Some(cursor) = payload["next_cursor"].as_str() else {
                assert_eq!(payload["truncated"], false);
                finished = true;
                break;
            };
            assert_eq!(payload["truncated"], true);
            arguments["cursor"] = json!(cursor);
        }
        assert!(finished, "the guidance cursor walk must terminate");
        assert_eq!(
            walked,
            expected.unwrap(),
            "no gaps, duplicates, or reordering"
        );
        let direct = client
            .call_tool(
                "get_section",
                json!({ "section_id": "cargo/commands%2Fcargo-metadata#json-format" }),
            )
            .await;
        let direct = &direct["result"]["structuredContent"];
        assert_eq!(direct["truncated"], false);
        assert_eq!(
            json_format_body.expect("the JSON Format section was returned"),
            direct["section"]["body"].as_str().unwrap()
        );
    }
    client.close_and_wait_clean().await;
}
