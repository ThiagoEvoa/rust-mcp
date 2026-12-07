//! End-to-end snapshot-selection proof for issue #145 (task [P1][QA]).
//!
//! The reported bug: `serve` loaded the embedded bundled snapshot at startup and
//! ignored the local runtime snapshot that `status` reports, so every tool and
//! resource answered from the bundle instead of the operator's selected snapshot.
//!
//! These tests spawn the REAL `rust-docs-mcp` binary over genuine OS stdio and
//! drive it with a raw JSON-RPC 2.0 client, so each assertion traverses the full
//! path `serve --data-dir X` (CLI) → `crate::mcp::serve` (startup snapshot
//! selection) → the handler (the five tools and the two resources). They never
//! construct the handler directly, per the task's constraint.
//!
//! Coverage of the task's acceptance criteria:
//!  * a valid local snapshot whose identity differs from the bundle is served by
//!    *all five tools and both resources* (criterion 1);
//!  * a missing or invalid local corpus falls back to the embedded seed and
//!    reports why on stderr (criterion 2);
//!  * a running process stays on its original snapshot until it is restarted,
//!    after which the new snapshot is selected (criterion 3);
//!  * `status` and the MCP server report the *same* snapshot for one data
//!    directory (criterion 4).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::time::timeout;

/// The snapshot id of the bundled seed — the identity `serve` *wrongly* reported
/// for every request before the fix.
const BUNDLED_SNAPSHOT_ID: &str = "rust-docs-bundled-seed";
/// The MCP protocol version this client negotiates.
const PROTOCOL_VERSION: &str = "2025-11-25";
/// The catalog resource URI (the server's live source-status view).
const CATALOG_URI: &str = "rust-docs://catalog";
/// An upper bound for every child operation, so a hung server fails loudly.
const BUDGET: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Corpus fixtures.
// ---------------------------------------------------------------------------

/// The committed bundled snapshot the test derives its fixtures from — changing
/// only the top-level `snapshot_id` yields a distinct, valid snapshot that shares
/// every section, hash, and cross-reference with the seed (the loader re-parses
/// and re-validates, so semantic validity is preserved).
fn bundled_snapshot_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("data/bundled/snapshot.json")
}

/// Write a valid local snapshot to `<data_dir>/corpus/manifest.json` carrying the
/// given `snapshot_id`, derived from the bundled snapshot by changing *only* the
/// top-level `snapshot_id`.
fn write_local_snapshot(data_dir: &Path, snapshot_id: &str) {
    let raw = std::fs::read(bundled_snapshot_path()).expect("read the bundled snapshot fixture");
    let mut manifest: Value =
        serde_json::from_slice(&raw).expect("parse the bundled snapshot fixture");
    manifest
        .as_object_mut()
        .expect("the bundled snapshot is a JSON object")
        .insert("snapshot_id".to_string(), json!(snapshot_id));
    let bytes = serde_json::to_vec(&manifest).expect("serialize the modified snapshot");

    let corpus_dir = data_dir.join("corpus");
    std::fs::create_dir_all(&corpus_dir).expect("create the data directory's corpus folder");
    std::fs::write(corpus_dir.join("manifest.json"), bytes).expect("publish the local snapshot");
}

/// A fresh, unique, empty data directory (a per-process unique temp dir,
/// following the `stdio_lifecycle`/`stdio_mcp` convention so concurrent test
/// processes never collide). Given to the child as `--data-dir`, it keeps the
/// process off the host's real `~/.cache`.
fn fresh_data_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rust-docs-mcp-serve-snapshot-{}-{}",
        std::process::id(),
        stamp
    ));
    std::fs::create_dir_all(&dir).expect("create the temporary data directory");
    dir
}

// ---------------------------------------------------------------------------
// The JSON-RPC-over-stdio client (drives the real binary).
// ---------------------------------------------------------------------------

/// A child `rust-docs-mcp serve` process driven over OS stdio, with its stderr
/// captured so a test can assert *why* the server chose its snapshot.
struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: tokio::io::BufReader<ChildStdout>,
    stderr: ChildStderr,
    next_id: u64,
}

impl Server {
    /// Spawn `rust-docs-mcp serve --data-dir <dir>`, wired for JSON-RPC over
    /// stdio, with stderr captured. The default logging level is `info`, so the
    /// "which snapshot is active, and why" diagnostic the server writes to stderr
    /// is captured (the task's "report why" requirement).
    async fn spawn(data_dir: &Path) -> Server {
        let mut child = Command::new(binary())
            .arg("serve")
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn the rust-docs-mcp binary");

        // Take the stdio handles *before* moving `child` into the struct, so the
        // (non-`Copy`) `Child` is still available to move after its pipes are
        // detached.
        let stdin = child
            .stdin
            .take()
            .expect("the child's stdin is piped and taken");
        let stdout = child
            .stdout
            .take()
            .expect("the child's stdout is piped and taken");
        let stderr = child
            .stderr
            .take()
            .expect("the child's stderr is piped and taken");

        Server {
            child,
            stdin,
            stdout: tokio::io::BufReader::new(stdout),
            stderr,
            next_id: 0,
        }
    }

    /// Send a JSON-RPC request on a single line and read the matching response.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.write_line(&message).await;

        loop {
            let line = self
                .read_line()
                .await
                .unwrap_or_else(|| panic!("server closed stdout while awaiting {method}"));
            let value: Value =
                serde_json::from_str(&line).unwrap_or_else(|_| panic!("non-JSON line: {line:?}"));
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
            // A server-initiated notification or a response for another id is
            // skipped; the request's own response follows.
        }
    }

    /// Send a JSON-RPC notification (no `id`, no response expected).
    async fn notify(&mut self, method: &str, params: Value) {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.write_line(&message).await;
    }

    async fn write_line(&mut self, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("serialize the request");
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .expect("write to the server's stdin");
        self.stdin.flush().await.expect("flush the server's stdin");
    }

    async fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        let n = match timeout(BUDGET, self.stdout.read_line(&mut line)).await {
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return None,
            Err(_) => panic!("the server took longer than {BUDGET:?} to respond"),
        };
        if n == 0 {
            return None;
        }
        Some(line.trim_end_matches(['\r', '\n']).to_string())
    }

    /// Complete the MCP handshake (initialize + `initialized` notification).
    async fn initialize(&mut self) {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "rust-docs-mcp-serve-snapshot-test", "version": "1" }
        });
        let response = self.request("initialize", params).await;
        assert_eq!(
            response.get("error"),
            None,
            "the server must initialize: {response}"
        );
        self.notify("notifications/initialized", json!({})).await;
    }

    /// Call `tools/call` and return the full response so the test can inspect
    /// the (structured) result or a typed error.
    async fn call_tool(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({ "name": name, "arguments": args }))
            .await
    }

    /// Read a resource by URI and return the full response.
    async fn read_resource(&mut self, uri: &str) -> Value {
        self.request("resources/read", json!({ "uri": uri })).await
    }

    /// Close our side of stdin (an EOF the stdio transport treats as the end of
    /// the session), wait for the process to exit, and return everything it wrote
    /// to stderr (the diagnostics that report *which* snapshot is served and why).
    async fn close_and_read_stderr(mut self) -> String {
        // Dropping the writer half closes the child's stdin, which ends the
        // session; the process then exits and closes its stderr.
        drop(self.stdin);
        let _ = timeout(BUDGET, self.child.wait()).await;
        let mut stderr = String::new();
        // The child has exited and closed its stderr, so this drains to EOF.
        let _ = timeout(BUDGET, self.stderr.read_to_string(&mut stderr)).await;
        stderr
    }
}

/// The `rust-docs-mcp` binary path: override with `RUST_DOCS_MCP_BINARY` so the
/// test can point at a specific build; otherwise use the test's own binary.
fn binary() -> PathBuf {
    std::env::var_os("RUST_DOCS_MCP_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_rust-docs-mcp")))
}

/// Every `snapshot_id` string anywhere in a response, so a test can assert the
/// server names exactly the expected snapshot and never the bundled seed.
fn snapshot_ids(response: &Value) -> Vec<String> {
    let mut found = Vec::new();
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    // Collect the `snapshot_id` of every object node, wherever it
                    // sits in the response tree.
                    if let ("snapshot_id", Value::String(id)) = (key.as_str(), child) {
                        out.push(id.clone());
                    }
                    walk(child, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            _ => {}
        }
    }
    walk(response, &mut found);
    found
}

/// Assert a `tools/call` response carries a result (no JSON-RPC error) and that
/// *every* `snapshot_id` it reports equals `expected` — and, when `not_bundled`
/// is true, never the bundled seed (the core regression of issue #145).
fn assert_serves_snapshot(response: &Value, expected: &str, not_bundled: bool) {
    assert_eq!(
        response.get("error"),
        None,
        "the call must succeed (no JSON-RPC error): {response}"
    );
    let ids = snapshot_ids(response);
    assert!(
        !ids.is_empty(),
        "the response must name its snapshot; got no snapshot_id: {response}"
    );
    for id in &ids {
        assert_eq!(id, expected, "a tool reported an unexpected snapshot id");
        assert!(
            !not_bundled || id != BUNDLED_SNAPSHOT_ID,
            "the server must NOT report the bundled seed; got it — the #145 regression"
        );
    }
}

// ---------------------------------------------------------------------------
// Acceptance 1: a valid local snapshot is served by all five tools and both
// resources.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn serve_serves_the_local_snapshot_for_all_tools_and_resources() {
    const LOCAL_ID: &str = "audit-local-snapshot";
    let data_dir = fresh_data_dir();
    write_local_snapshot(&data_dir, LOCAL_ID);

    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    // All five tools answer from the local snapshot, never the seed.
    let list = server.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&list, LOCAL_ID, true);

    let search = server
        .call_tool("search_docs", json!({ "query": "C-CONV" }))
        .await;
    assert_serves_snapshot(&search, LOCAL_ID, true);

    let section = server
        .call_tool(
            "get_section",
            json!({ "section_id": "api-guidelines/about#rust-api-guidelines" }),
        )
        .await;
    assert_serves_snapshot(&section, LOCAL_ID, true);

    let checklist = server
        .call_tool("get_api_checklist", json!({ "category": "Naming" }))
        .await;
    assert_serves_snapshot(&checklist, LOCAL_ID, true);

    let guidance = server
        .call_tool("get_command_guidance", json!({ "command": "cargo build" }))
        .await;
    assert_serves_snapshot(&guidance, LOCAL_ID, true);

    // The catalog resource names the local snapshot.
    let catalog = server.read_resource(CATALOG_URI).await;
    assert_eq!(
        catalog.get("error"),
        None,
        "the catalog resource must read: {catalog}"
    );
    let contents = catalog["result"]["contents"]
        .as_array()
        .expect("the catalog resource returns a contents array");
    let text = contents[0]["text"].as_str().expect("a JSON text payload");
    let payload: Value = serde_json::from_str(text).expect("the catalog text is JSON");
    assert_eq!(
        payload.get("snapshot_id"),
        Some(&json!(LOCAL_ID)),
        "the catalog resource must name the local snapshot"
    );

    // The section resource serves a section that exists in the local snapshot
    // (the section ids are identical across the derived snapshot).
    let section_uri = format!(
        "rust-docs://snapshots/{LOCAL_ID}/sections/api-guidelines/about#rust-api-guidelines"
    );
    let section_resource = server.read_resource(&section_uri).await;
    assert_eq!(
        section_resource.get("error"),
        None,
        "the section resource must read: {section_resource}"
    );
    let contents = section_resource["result"]["contents"]
        .as_array()
        .expect("the section resource returns a contents array");
    let text = contents[0]["text"].as_str().expect("a JSON text payload");
    let payload: Value = serde_json::from_str(text).expect("the section resource text is JSON");
    assert_eq!(
        payload["section"]["id"],
        json!("api-guidelines/about#rust-api-guidelines"),
        "the section resource serves the requested section"
    );

    // The server reports, on stderr, that it is serving the *local* snapshot
    // (and not the bundled seed).
    let stderr = server.close_and_read_stderr().await;
    assert!(
        stderr.contains("local snapshot") && stderr.contains(LOCAL_ID),
        "the server must report the local snapshot on stderr; got: {stderr}"
    );
    assert!(
        !stderr.contains("embedded bundled snapshot"),
        "the server must not fall back to the bundle when a valid local snapshot exists; got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Acceptance 3 (issue #155): a spawned stdio `serve` over a synced corpus
// resolves the three named Clippy lint sections by id — `clippy::unwrap_used`,
// `clippy::clone_on_copy`, and `clippy::needless_return` — proving the per-lint
// catalog sections published by the sync are retrievable end-to-end through the
// assembled stdio client seam (not just the library API).
// ---------------------------------------------------------------------------

/// AC3 (issue #155): the three named Clippy lint sections resolve via
/// `get_section` over a spawned stdio server. `unwrap_used` and `clone_on_copy`
/// predate the sync; `needless_return` arrives only through the newly-connected
/// catalog. A local snapshot (derived from the issue #155-bundled snapshot, which
/// now carries the per-lint catalog) is the corpus the server serves; each of the
/// three section ids resolves with a non-empty body and the right provenance.
#[tokio::test]
async fn spawned_serve_resolves_the_three_named_clippy_lints() {
    const LOCAL_ID: &str = "audit-clippy-catalog";
    let data_dir = fresh_data_dir();
    // The local snapshot is derived from the bundled snapshot, which the issue
    // #155 sync now publishes with the per-lint catalog (including
    // `needless_return`).
    write_local_snapshot(&data_dir, LOCAL_ID);

    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    for section_id in [
        "clippy/clippy-catalog#unwrap_used",
        "clippy/clippy-catalog#clone_on_copy",
        "clippy/clippy-catalog#needless_return",
    ] {
        let response = server
            .call_tool("get_section", json!({ "section_id": section_id }))
            .await;
        assert_eq!(
            response.get("error"),
            None,
            "`get_section` must resolve {section_id} over the spawned server, got: {response}"
        );
        let section = &response["result"]["structuredContent"]["section"];
        // The resolved section names its own id and the `clippy` source, and
        // carries its captured content identity and canonical URL (provenance),
        // plus a non-empty normalized body.
        assert_eq!(
            section.get("id").and_then(Value::as_str),
            Some(section_id),
            "the resolved section must name the requested id {section_id}"
        );
        assert_eq!(
            section.get("source").and_then(Value::as_str),
            Some("clippy"),
            "the resolved section must name the clippy source"
        );
        assert!(
            section
                .get("content_hash")
                .and_then(Value::as_str)
                .is_some_and(|h| !h.is_empty()),
            "the resolved {section_id} section must carry a content hash"
        );
        assert!(
            section
                .get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| !b.trim().is_empty()),
            "the resolved {section_id} section must carry a non-empty body"
        );
    }

    server.close_and_read_stderr().await;
}

#[tokio::test]
async fn bundled_search_finds_workspace_doctest_and_lint_documentation() {
    let data_dir = fresh_data_dir();
    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    for (source, query, chapter) in [
        (
            "cargo",
            "workspace dependency inheritance",
            "/cargo/reference/workspaces.html",
        ),
        (
            "rustdoc",
            "How to write doctests?",
            "/rustdoc/write-documentation/documentation-tests.html",
        ),
        (
            "clippy",
            "clippy::needless_borrow",
            "/stable/index.html#needless_borrow",
        ),
        (
            "clippy",
            "manual_let_else",
            "/stable/index.html#manual_let_else",
        ),
    ] {
        let response = server
            .call_tool(
                "search_docs",
                json!({ "source": source, "query": query, "limit": 5 }),
            )
            .await;
        let hits = response["result"]["structuredContent"]["hits"]
            .as_array()
            .expect("search hits");
        assert!(
            hits.iter().any(|hit| {
                hit["citations"][0]["url"]
                    .as_str()
                    .is_some_and(|url| url.contains(chapter))
            }),
            "{query} should surface {chapter} in the first page: {response}"
        );
    }
    server.close_and_read_stderr().await;
    std::fs::remove_dir_all(data_dir).expect("remove scratch corpus");
}

// ---------------------------------------------------------------------------
// Acceptance 2: a missing or invalid local corpus falls back to the embedded
// seed and reports why.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_local_corpus_falls_back_to_embedded_and_reports_why() {
    // The data directory exists but has no `corpus/manifest.json`, so the
    // loader falls back to the embedded seed.
    let data_dir = fresh_data_dir();

    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    let list = server.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&list, BUNDLED_SNAPSHOT_ID, false);

    // The diagnostic states the fallback reason.
    let stderr = server.close_and_read_stderr().await;
    assert!(
        stderr.contains("embedded bundled snapshot"),
        "the server must report that it fell back to the embedded seed; got: {stderr}"
    );
}

#[tokio::test]
async fn invalid_local_corpus_falls_back_to_embedded_and_reports_why() {
    // Publish a syntactically corrupt manifest: the loader rejects it and falls
    // back to the embedded seed, reporting why on stderr.
    let data_dir = fresh_data_dir();
    let corpus_dir = data_dir.join("corpus");
    std::fs::create_dir_all(&corpus_dir).expect("create the corpus folder");
    std::fs::write(corpus_dir.join("manifest.json"), b"not a snapshot manifest")
        .expect("write the corrupt manifest");

    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    let list = server.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&list, BUNDLED_SNAPSHOT_ID, false);

    let stderr = server.close_and_read_stderr().await;
    assert!(
        stderr.contains("embedded bundled snapshot"),
        "an invalid local corpus must fall back to the embedded seed; got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Regression for review finding S-1: a corrupt/invalid local snapshot must report
// a *distinct* "why" from an absent one. Before the fix, both fell back to the
// embedded seed with the same generic "no valid local snapshot" message, so an
// operator with a corrupt local snapshot could not tell it apart from a fresh
// install. Now the fallback diagnostic distinguishes the two. This test drives
// the real binary over stdio (CLI → startup → handler), per the task constraint.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn corrupt_local_reports_a_distinct_reason_from_an_absent_one() {
    // (1) No local snapshot at all: the fallback reports that none is present.
    let absent_dir = fresh_data_dir();
    let mut absent_server = Server::spawn(&absent_dir).await;
    absent_server.initialize().await;
    let _ = absent_server.call_tool("list_sources", json!({})).await;
    let absent_stderr = absent_server.close_and_read_stderr().await;
    assert!(
        absent_stderr.contains("no local snapshot present"),
        "an absent local snapshot must report that none is present; got: {absent_stderr}"
    );
    assert!(
        !absent_stderr.contains("present but invalid"),
        "an absent local snapshot must not look like a corrupt one; got: {absent_stderr}"
    );

    // (2) A corrupt local snapshot: the fallback reports that it is present but
    //     invalid, carrying the load/validation reason.
    let corrupt_dir = fresh_data_dir();
    let corpus_dir = corrupt_dir.join("corpus");
    std::fs::create_dir_all(&corpus_dir).expect("create the corpus folder");
    std::fs::write(corpus_dir.join("manifest.json"), b"not a snapshot manifest")
        .expect("write the corrupt manifest");
    let mut corrupt_server = Server::spawn(&corrupt_dir).await;
    corrupt_server.initialize().await;
    let _ = corrupt_server.call_tool("list_sources", json!({})).await;
    let corrupt_stderr = corrupt_server.close_and_read_stderr().await;
    assert!(
        corrupt_stderr.contains("local snapshot present but invalid"),
        "a corrupt local snapshot must report that it is present but invalid; got: {corrupt_stderr}"
    );
    assert!(
        !corrupt_stderr.contains("no local snapshot present"),
        "a corrupt local snapshot must not look like an absent one; got: {corrupt_stderr}"
    );

    // The two fallback diagnostics must be distinct — the core of the finding.
    assert_ne!(
        absent_stderr, corrupt_stderr,
        "the absent and corrupt fallback diagnostics must differ: \nabsent:  {absent_stderr}\ncorrupt: {corrupt_stderr}"
    );

    // Both still fall back to the embedded seed (behavior preserved).
    assert!(
        absent_stderr.contains("embedded bundled snapshot")
            && corrupt_stderr.contains("embedded bundled snapshot"),
        "both cases must still fall back to the embedded bundled snapshot; absent: {absent_stderr}; corrupt: {corrupt_stderr}"
    );
}

// ---------------------------------------------------------------------------
// Acceptance 3: a running process stays on its original snapshot until it is
// restarted; the restart selects the newly published snapshot.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_running_process_keeps_its_snapshot_until_restarted() {
    let data_dir = fresh_data_dir();
    write_local_snapshot(&data_dir, "audit-v1");

    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    // The running process reports v1.
    let first = server.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&first, "audit-v1", true);

    // While it runs, publish a *different* snapshot to the same path.
    write_local_snapshot(&data_dir, "audit-v2");

    // No hot reload: the same running process still reports v1.
    let second = server.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&second, "audit-v1", true);

    // End this process.
    let _ = server.close_and_read_stderr().await;

    // A *new* process selects the newly published snapshot.
    let mut restarted = Server::spawn(&data_dir).await;
    restarted.initialize().await;
    let third = restarted.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&third, "audit-v2", true);

    let stderr = restarted.close_and_read_stderr().await;
    assert!(
        stderr.contains("audit-v2"),
        "the restarted process must report the newly published snapshot; got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Acceptance 4: `status` and the MCP server report the *same* snapshot for one
// data directory.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn status_and_mcp_identity_agree_for_the_same_data_dir() {
    const LOCAL_ID: &str = "audit-shared-snapshot";
    let data_dir = fresh_data_dir();
    write_local_snapshot(&data_dir, LOCAL_ID);

    // `status` reports the local snapshot's id on stderr.
    let output = Command::new(binary())
        .arg("status")
        .arg("--data-dir")
        .arg(&data_dir)
        .output()
        .await
        .expect("run the `status` subcommand");
    assert!(
        output.status.success(),
        "`status` must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status_stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        status_stderr.contains(LOCAL_ID),
        "`status` must report the local snapshot's id; got: {status_stderr}"
    );

    // The MCP server, for the same data directory, must report the same id.
    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;
    let list = server.call_tool("list_sources", json!({})).await;
    assert_serves_snapshot(&list, LOCAL_ID, true);

    let _ = server.close_and_read_stderr().await;
}

// ---------------------------------------------------------------------------
// Issue #206: a long snapshot id keeps every advertised continuation readable.
//
// The old full-form continuation cursor duplicated the snapshot id inside the
// continuation URI — raw in the path and again inside the serialized cursor —
// so for a long accepted snapshot id the advertised `next_page_uri` ran past
// the 4,096-byte identifier cap, and reading that link verbatim was rejected
// by the same server that advertised it. The compact continuation keeps every
// advertised link within the cap. This test drives the real binary over stdio
// against a fixture whose only change is a 2,007-byte snapshot id.
// ---------------------------------------------------------------------------

/// Follow the catalog's continuation stream from `start_uri`, reading only the
/// URIs each page returns, and collect every page's command keys in page
/// order. Every advertised continuation must stay within the identifier cap,
/// no page URI may repeat (a continuation must always advance), and the walk
/// must terminate within a bounded page count. Returns the walked keys and the
/// number of pages visited.
async fn walk_continuations(server: &mut Server, start_uri: &str) -> (Vec<String>, usize) {
    /// The per-identifier cap the handler boundary enforces.
    const MAX_IDENTIFIER_BYTES: usize = 4096;
    let mut walked: Vec<String> = Vec::new();
    let mut visited: Vec<String> = Vec::new();
    let mut pages = 0usize;
    let mut next_uri = Some(start_uri.to_string());
    while let Some(uri) = next_uri {
        assert!(
            !visited.contains(&uri),
            "the walk repeats a page URI ({uri}); a continuation must always advance"
        );
        visited.push(uri.clone());
        let response = server.read_resource(&uri).await;
        assert_eq!(
            response.get("error"),
            None,
            "the page at {uri} must read: {response}"
        );
        let contents = response["result"]["contents"]
            .as_array()
            .expect("every page returns a contents array");
        let text = contents[0]["text"].as_str().expect("a JSON text payload");
        let payload: Value = serde_json::from_str(text).expect("the page text is JSON");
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
            let next = payload["next_page_uri"]
                .as_str()
                .expect("a truncated page carries the concrete continuation URI");
            assert!(
                next.len() <= MAX_IDENTIFIER_BYTES,
                "the advertised continuation stays within the \
                 {MAX_IDENTIFIER_BYTES}-byte identifier cap, but was {} bytes: {next}",
                next.len()
            );
            Some(next.to_string())
        } else {
            // The final page advertises no continuation in either form.
            assert!(
                payload["next_page_uri"].is_null(),
                "the final page carries no continuation URI: {payload}"
            );
            None
        };
        assert!(
            pages <= 64,
            "the walk must terminate within a bounded page count"
        );
    }
    (walked, pages)
}

/// #206 (AC1): with a 2,007-byte snapshot id — valid under the id grammar, but
/// long enough that the old full-form cursor doubled it inside the
/// continuation URI — every continuation advertised on both the root and the
/// dedicated catalog paths stays within the 4,096-byte identifier cap and can
/// be followed to completion: the concatenated page keys reproduce
/// `list_sources`'s full ordered inventory — no skips, no duplicates, no
/// repeated pages.
#[tokio::test]
async fn a_long_snapshot_id_keeps_advertised_continuations_readable_over_stdio() {
    // A 2,007-byte id: valid under the id grammar (alphanumeric, no length
    // bound at acceptance), but twice its length inside the old full-form
    // continuation URI pushed the concrete URI past the identifier cap.
    let long_id = "a".repeat(2_007);
    let data_dir = fresh_data_dir();
    write_local_snapshot(&data_dir, &long_id);

    let mut server = Server::spawn(&data_dir).await;
    server.initialize().await;

    // Ground truth: the full ordered inventory and the dedicated page URI
    // `list_sources` advertises.
    let list = server.call_tool("list_sources", json!({})).await;
    assert_eq!(list.get("error"), None, "list_sources must succeed: {list}");
    let structured = &list["result"]["structuredContent"];
    assert_eq!(
        structured["snapshot_id"],
        json!(long_id),
        "list_sources names the long-id snapshot"
    );
    let inventory: Vec<String> = structured["commands"]
        .as_array()
        .expect("list_sources carries the command keys")
        .iter()
        .filter_map(|key| key.as_str().map(str::to_string))
        .collect();
    assert!(!inventory.is_empty(), "the catalog inventory is non-empty");
    let catalog_uri = structured["command_catalog_uri"]
        .as_str()
        .expect("list_sources names the command-catalog URI")
        .to_string();
    assert_eq!(
        catalog_uri,
        format!("rust-docs://snapshots/{long_id}/commands"),
        "the catalog URI carries the long-id snapshot"
    );

    // Walk both paths — the root catalog and the dedicated command page —
    // following only the continuation URIs each page returns.
    for (surface, start) in [
        ("the root catalog", CATALOG_URI.to_string()),
        ("the dedicated catalog page", catalog_uri.clone()),
    ] {
        let (walked, pages) = walk_continuations(&mut server, &start).await;
        assert!(
            pages >= 2,
            "{surface} must split into at least two pages under the long-id \
             fixture, got {pages}"
        );
        assert_eq!(
            walked, inventory,
            "{surface}: following only the returned continuation URIs \
             concatenates to the full ordered inventory — no skips, no \
             duplicates, no repeats"
        );
    }

    server.close_and_read_stderr().await;
}
