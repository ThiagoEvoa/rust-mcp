//! The MCP protocol surface: the server handler, its stdio driver, and the
//! typed error mapping that turns `rmcp` errors into actionable diagnostics.
//!
//! Task [002] established the package shape. This module carries task
//! [**005**]: **a minimal, real `rmcp` MCP server** — the *lifecycle skeleton*
//! that task [003] wires to the `serve` CLI command and that task [050]
//! ("Run server over stdio") later extends with the catalog/section resources
//! and the five tools.
//!
//! What M1 proves here (and nothing more):
//!
//! * the server compiles and boots on the pinned rmcp **3.8.0** SDK;
//! * it advertises a stable implementation identity via [`ServerHandler::get_info`]
//!   (asserted by the synchronous `get_info` unit test in [`crate::tests`]);
//! * a client can negotiate a protocol version, exchange the handshake, and
//!   disconnect **cleanly**, after which the runtime task ends on its own —
//!   the "no orphaned processes" half of task [005], proven by the spawned-binary
//!   stdio test in [`tests/stdio_lifecycle.rs`], which runs the *real*
//!   `rust-docs-mcp serve` binary and drives it with the JSON-RPC protocol over
//!   genuine OS stdio.
//!
//! *Note on the client.* We deliberately do **not** stand up an in-process
//! `rmcp` client against a `tokio::io::duplex` pipe: the SDK's
//! `RunningService` tasks are `!Send` and bind to a `LocalSpawner`, so a
//! black-box client check would need to replicate the SDK's own runtime
//! setup. The spawned-binary test instead exercises the production path over
//! the real transport, which is the more authoritative check anyway.
//! What the M1 skeleton deliberately did **not** do — each item has since
//! landed in a later milestone, recorded here for provenance:
//!
//! * **Capabilities — superseded by M4 ([057]).** The M1 skeleton advertised
//!   *no* tool or resource capabilities. `[057]` wired the handler, and
//!   `get_info` now advertises **exactly** `tools` + `resources`
//!   (`ServerCapabilities::builder().enable_tools().enable_resources()`) and
//!   dispatches all five tools and the two catalog/section resource URIs.
//!   "Advertise only what is implemented" ([plan.md](../plan.md) §6) still
//!   governs: nothing else (`prompts`, `completions`, `logging`,
//!   `experimental`, `extensions`) is advertised, and no transport other than
//!   stdio is built. The full client + protocol matrix and the unsupported
//!   combinations are recorded in
//!   [`docs/COMPATIBILITY.md`](../docs/COMPATIBILITY.md) §10 (task [058]).
//! * **Corpus / data directory — superseded by M2/M4 ([018]-[022], [050]).**
//!   The M1 skeleton touched no corpus; the immutable snapshot load and the
//!   "no valid snapshot → exit without serving an empty server" gate landed in
//!   M2/M4.
//! * **CLI stdio wiring — superseded by [003].** The `serve` CLI command runs
//!   the server over genuine OS stdio; the spawned-binary tests
//!   ([`tests/stdio_lifecycle.rs`](../tests/stdio_lifecycle.rs) and
//!   [`tests/stdio_mcp.rs`](../tests/stdio_mcp.rs)) drive that production
//!   path with a raw JSON-RPC 2.0 client.
//!
//! # Error mapping
//!
//! Runtime/startup failures (transport init, a transport-level error, runtime
//! construction) are lifted into the project's typed
//! [`AppError`](crate::error::AppError) via `runtime_start`, preserving the
//! underlying cause for M4 diagnostics ([task 004](../plan.md#task-004)).
//! The [`rmcp`](https://docs.rs/rmcp) protocol-level errors that *clients* see
//! (e.g. an unsupported protocol version) are not mapped here: they are returned
//! *within* the protocol, not surfaced through the start path.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, ErrorCode, Implementation, ListResourcesResult,
        ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
        ReadResourceResult, ResourceContents, ServerCapabilities, ServerConfig,
    },
    service::{RequestContext, RunningService},
};

use crate::commands::CommandCatalog;
use crate::error::{AppError, AppResult};
use crate::model::SnapshotManifest;
use crate::provenance::{Instant, StaleThreshold};
use crate::search::SectionIndex;

/// Protocol / tool error mapping for task `[048][M4]` (AC2): maps the crate's
/// internal retrieval errors to version-aware `rmcp` [`rmcp::model::ErrorData`]
/// without leaking internal paths or stack traces. See that module for the
/// [`ErrorClass`](protocol_error::ErrorClass) /
/// [`ProtocolError`](protocol_error::ProtocolError) API and the `2026-07-28`
/// error-code upgrade.
pub mod protocol_error;

/// The `list_sources` MCP tool ([049][M4]): builds the catalog entry-point
/// response from the active snapshot.
pub mod list_sources;

/// The `search_docs` MCP tool ([050][M4]): answers a query/source/limit/cursor
/// request against the active snapshot by composing the [034]/[035] ranked,
/// exact-match, source-filtered search, the [037] bounded/cursor-paginated page,
/// the [038] query validation and "useful empty" guidance, and the [036] section
/// reads for excerpts and citations, mapping failures through the [048]
/// `ProtocolError` mapping, and assembling the result as a `CallToolResult`.
pub mod search_docs;

/// The `get_section` MCP tool ([051][M4]): resolves a server-issued section id
/// to a section's complete record — Markdown body, heading context, citations,
/// source freshness, and snapshot identity — served from the active snapshot,
/// paginating over-cap bodies through the [037] continuation cursor and mapping
/// a missing id through the [048] `ProtocolError` mapping.
pub mod get_section;

/// The `get_api_checklist` MCP tool ([052][M4]): lists the snapshot's
/// API-guideline checklist entries — each its upstream `code`, `title`,
/// `category`, checklist `location`, and explanatory section ids — optionally
/// filtered by a single category and paginated by a [037] continuation cursor,
/// composing the [036] checklist read (which verifies every explanation
/// resolves), mapping an unknown category and a dangling citation through the
/// [048] `ProtocolError` contract, and assembling the result as a
/// `CallToolResult`.
pub mod get_api_checklist;

/// The `get_command_guidance` MCP tool ([053][M4]): the fifth and final M4
/// tool. Reads the source-backed documentation for one canonical command key
/// (e.g. `cargo test`) — its catalog entry (purpose, documented syntax, examples,
/// prerequisites, version/stability qualifications, and the separately-labeled
/// maintainer effect notes) plus the source-backed sections it cites — served
/// from the active snapshot and paginated over-cap section bodies through a [037]
/// continuation cursor. It composes the [039]–[043] command catalog lookup
/// (which validates the key at the [007] boundary, so a shell operator or
/// unsupported key is refused, never executed), the [036] section read, and the
/// [037] cursor, mapping a malformed / unsupported key, a dangling citation, and a
/// bad cursor through the [048] `ProtocolError` contract, and assembling the
/// result as a `CallToolResult`. It retrieves documentation only — it executes no
/// command and touches no filesystem or network.
pub mod get_command_guidance;
pub mod resources;

/// The `instructions` text advertised on every `initialize` handshake by
/// [`DocsServer::get_info`] ([056][M4]): the plan's §7 "Agent workflow and
/// client integration" sequence, plus the retrieval-versus-execution and
/// stale/unknown-compatibility boundaries. This module is the single owner of the
/// `instructions` string the skeleton hands to
/// `ServerConfig::with_instructions`, keeping the capability surface empty until
/// handler dispatch lands later in M4.
pub mod instructions;

/// The typed MCP tool/resource schemas for task `[048][M4]` (AC1): the
/// request/response shapes and catalog/section resource payloads that the five
/// tools and two resources speak, plus a conformance check that a value
/// serialised by this crate agrees with its generated `schemars` schema. See
/// that module for the type catalogue and the agreement tests.
pub mod schema;

/// [060][M4] — the offline-surface and access-boundary proofs: that the
/// assembled MCP surface (all five tools + the two resource reads) serves
/// offline over the embedded bundle, and that adversarial inputs (a
/// shell-operator command key, a caller-forged URL / filesystem path /
/// path-traversal / foreign-snapshot URI) are refused at the exact
/// `dispatch_call` / `dispatch_read` boundary — never executed, fetched, or read.
/// Test-only: it reaches the `pub(crate)` `dispatch_call` / `dispatch_read` seam
/// on [`DocsServer`].
#[cfg(test)]
mod offline_boundaries;

/// The documentation MCP server handler.
///
/// It owns the single immutable snapshot (plan §5) it serves for its entire
/// lifetime, plus the command catalog the `get_command_guidance` tool and the
/// catalog resource read over, and an `as_of` instant and staleness
/// `threshold` the per-source freshness verdict is judged against. All state is
/// `Clone + Send + Sync`, so the handler is cheaply clonable and safe to share
/// across the connection. It advertises the `tools` and `resources`
/// capabilities and dispatches all five tools and the two resource URIs.
#[derive(Clone, Debug)]
pub struct DocsServer {
    /// The immutable snapshot the handler serves for its entire lifetime.
    manifest: SnapshotManifest,
    /// The command catalog the `get_command_guidance` tool and catalog resource read over.
    catalog: CommandCatalog,
    /// The staleness threshold the per-source freshness verdict is judged against.
    threshold: StaleThreshold,
    /// The in-memory section index, built **once** over the served snapshot and
    /// shared across every request (issue #175). A request resolves section ids
    /// and ranks queries through this one index instead of rebuilding it per
    /// request — the regression that made `command_guidance` and `search_docs`
    /// O(corpus) on every call. `Arc` keeps a handler `Clone` cheap: a clone
    /// shares the same index rather than rebuilding it.
    index: Arc<SectionIndex>,
}

impl DocsServer {
    /// Build the handler over the shipped, in-memory bundled snapshot with a
    /// default staleness threshold. Freshness uses the wall clock per request.
    ///
    /// The bundled snapshot is always present (it is a compile-time-embedded,
    /// validated corpus), so this is the server's always-valid offline fallback:
    /// it never starts an apparently-healthy empty server (plan §5). It is used
    /// by the transport-independent unit tests; the `serve` CLI dispatch instead
    /// builds the handler from the *selected* runtime snapshot through
    /// [`DocsServer::with_snapshot`], so a freshly `sync`-ed local snapshot is
    /// served rather than the embedded seed.
    ///
    /// It exists only for the `#[cfg(test)]` unit tests, which pin the handler
    /// over the embedded seed without a data directory; production `serve` never
    /// calls it, so it is test-gated to avoid a dead-code warning under
    /// `clippy -D warnings`.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_snapshot(crate::bundled::manifest())
    }

    /// Build the handler over an already-selected, immutable `manifest`.
    ///
    /// The `serve` CLI dispatch selects the fixed runtime snapshot **once** at
    /// startup — the local published snapshot when present, otherwise the
    /// validated snapshot embedded in the binary (`plan.md` §5, "keep one
    /// snapshot fixed for the process lifetime … no hot reload") — and hands its
    /// manifest here. The handler owns that manifest by value and serves it for
    /// its entire lifetime; a later `sync` that publishes a newer snapshot to
    /// disk cannot change a process already serving this one. `as_of` is read
    /// from the wall clock and the threshold is the plan's seven-day default,
    /// matching [`DocsServer::new`].
    pub fn with_snapshot(manifest: SnapshotManifest) -> Self {
        // [149] The catalog the handler serves is the snapshot's *own* command
        // catalog — the same entries `list_sources` and the catalog resource
        // read — rather than the fixed `combined()` set. A catalog derived this
        // way can only name keys whose sections the snapshot carries, so a
        // `get_command_guidance` lookup never dangles (AC1); an empty snapshot
        // advertises no keys rather than keys it cannot resolve (AC3). Cloning
        // the (small) command list keeps the owned `manifest` intact for the
        // section index the lookups resolve against.
        let catalog = CommandCatalog::from_entries(manifest.body.commands.clone());

        // issue #175: build the in-memory section index exactly once, over the
        // snapshot the handler will serve, and share it across every request. A
        // request resolves section ids and ranks queries through this one index
        // instead of rebuilding it per request — the fix for the O(corpus)
        // per-request rebuild regression. `Arc` keeps a handler `Clone` cheap: a
        // clone shares the index, it does not rebuild it.
        let index = Arc::new(SectionIndex::build(&manifest));

        // issue #175: validate that every catalog entry's cited sections resolve
        // in this snapshot, reusing the just-built index, at activation (not per
        // request). A well-formed snapshot always passes; a hand-built or drifted
        // one is reported on stderr but never aborts serving — the per-request
        // lookup still refuses a dangling citation with a typed error.
        if let Err(err) = catalog.validate_citations_indexed(index.as_ref()) {
            tracing::warn!("rust-docs-mcp: snapshot citation validation reported an issue: {err}");
        }

        Self {
            manifest,
            catalog,
            index,
            threshold: StaleThreshold::default(),
        }
    }
}

impl ServerHandler for DocsServer {
    /// Advertise the implementation identity and the `tools` + `resources`
    /// capabilities.
    ///
    /// `server_info` carries the binary's name and version so the client can
    /// tell *which* server it is talking to; `capabilities` now advertises the
    /// `tools` and `resources` surfaces the handler dispatches (plan §6,
    /// "advertise only what is implemented"); `instructions` advertises the
    /// plan's §7 agent workflow (retrieval versus execution, stale/unknown
    /// compatibility, adapt-to-the-repository), owned by
    /// [`crate::mcp::instructions::INSTRUCTIONS`]. The default
    /// `supported_protocol_versions` returns the SDK's full `KNOWN_VERSIONS`,
    /// and the default `initialize`/`discover` handshake negotiates the highest
    /// mutually supported, client-requested version — which is exactly what the
    /// lifecycle tests assert.
    fn get_info(&self) -> ServerConfig {
        // Advertise *exactly* the two capabilities this handler dispatches —
        // `tools` + `resources` — and nothing else (plan §6, "advertise only
        // what is implemented"). Notably **not** advertised: `prompts`,
        // `completions`, `logging`, `experimental`, and `extensions` (rmcp
        // omits any capability we do not `.enable_*()` via
        // `skip_serializing_if = "Option::is_none"`), and no transport other
        // than stdio is built. The full client + protocol matrix and the
        // unsupported combinations are recorded in `docs/COMPATIBILITY.md` §10
        // (task [058]); the unit test `get_info_advertises_exactly_tools_and_resources`
        // guards this set.
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(crate::mcp::instructions::INSTRUCTIONS)
    }

    /// List the five documentation tools. The `list_tools` cursor is accepted
    /// but unused: the catalog is small and returned whole.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            crate::mcp::schema::all_tools(),
        ))
    }

    /// List the active snapshot's resources, paginated.
    ///
    /// [057][M4] / [055]: discovery is snapshot-bound and bounded. [055]
    /// introduced the section resource; [057] wired `list_resources`. Issue #172
    /// fixed the bug where this handler *ignored its request* and returned a fixed,
    /// unbound `rust-docs://section/{id}` template that no read could satisfy
    /// (`read_resource` parses `rust-docs://snapshots/{snapshot}/sections/{id}`).
    /// Now every advertised URI is a *concrete, readable* section URI derived from
    /// the active snapshot — paged by the [055]
    /// [`section_resource_inventory`](crate::mcp::resources::section_resource_inventory)
    /// under the [037] continuation cursor (a foreign or malformed cursor is a typed
    /// `INVALID_PARAMS`, never a wrong page or a panic), with the `rust-docs://catalog`
    /// resource leading the first page. The request's continuation cursor is read
    /// from the paginated request and capped at the handler boundary (#154) before
    /// it is decoded, so an over-long cursor is a bounded `INVALID_PARAMS`, not an
    /// echo into a cursor error. Continuation pages carry only section resources;
    /// the catalog leads only the first (cursor-less) page.
    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let version = context.protocol_version();
        // #172: read the request's continuation cursor and cap it at the handler
        // boundary — an over-long cursor is a bounded `INVALID_PARAMS` before it is
        // decoded (mirrors the tool-call cursor cap in `dispatch_call`).
        let cursor = request.as_ref().and_then(|request| request.cursor.clone());
        if let Some(cursor) = &cursor {
            cap_identifier("cursor", cursor, version.as_ref())?;
        }
        // Page the active snapshot's section resources. A malformed or foreign
        // cursor is a typed `INVALID_PARAMS` through the [048] `ProtocolError`
        // contract, never a wrong page or a panic.
        let inventory = crate::mcp::resources::section_resource_inventory(
            &self.manifest,
            None,
            cursor.as_deref(),
        )
        .map_err(|error| bounded_map(error, version.as_ref()))?;

        // The catalog resource leads the first page only (a fresh discovery, no
        // cursor); a continuation page carries section resources alone. Every
        // section resource is a concrete URI the active snapshot actually serves,
        // built from the inventory's own URIs so the advertised identity and the
        // readable identity are one and the same.
        let mut resources: Vec<_> =
            Vec::with_capacity(inventory.uris.len() + usize::from(cursor.is_none()));
        if cursor.is_none() {
            resources.push(crate::mcp::schema::catalog_resource());
        }
        for uri in &inventory.uris {
            resources.push(crate::mcp::resources::section_resource_from_uri(uri));
        }
        let mut result = ListResourcesResult::with_all_items(resources);
        // The continuation cursor is the inventory's; a final page carries `None`.
        result.next_cursor = inventory.next_cursor;
        Ok(result)
    }

    /// Route a tool call to its module and lift its typed error into a
    /// version-aware [`ErrorData`].
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let version = context.protocol_version();
        self.dispatch_call(request, version.as_ref()).await
    }

    /// Route a `read_resource` request to the catalog or section resource view
    /// and render it as a JSON text resource.
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let version = context.protocol_version();
        self.dispatch_read(request, version.as_ref()).await
    }
}

// ---------------------------------------------------------------------------
// #154 response-bounding helpers.
//
// The 32 KiB response cap bounds a *successful* page; the error path needs the
// same protection. These two helpers apply the two layers defined in
// [`protocol_error`] — the handler-boundary input cap and the final serialized-
// size backstop — at the dispatch seam, so no error response can exceed the cap.

/// Cap a user-controlled identifier string at
/// [`protocol_error::MAX_IDENTIFIER_BYTES`], returning its version-aware,
/// size-bounded `INVALID_PARAMS` [`ErrorData`] when it exceeds the cap.
///
/// Applied at the handler boundary ([`DocsServer::dispatch_call`] /
/// [`dispatch_read`]) so an over-long input is rejected *before* it reaches a
/// handler's not-found mapping, and never echoes into an over-cap error response
/// (#154). The rejection carries a bounded preview plus the original byte
/// length, not the full input.
fn cap_identifier(
    field: &'static str,
    value: &str,
    version: Option<&rmcp::model::ProtocolVersion>,
) -> Result<(), ErrorData> {
    protocol_error::check_identifier(field, value)
        .map_err(|error| protocol_error::bound_error(protocol_error::map(error, version)))
}

/// Map an internal retrieval error to a version-aware, size-bounded
/// [`ErrorData`]: the version-aware code upgrade ([`protocol_error::map`]) then
/// the final serialized-size backstop ([`protocol_error::bound_error`]), so no
/// error response can exceed the 32 KiB cap even if an input cap is bypassed.
fn bounded_map<E: protocol_error::ProtocolError>(
    error: E,
    version: Option<&rmcp::model::ProtocolVersion>,
) -> ErrorData {
    protocol_error::bound_error(protocol_error::map(error, version))
}

impl DocsServer {
    /// Dispatch a `call_tool` request by tool name. Deserializes the request
    /// arguments into the tool's typed request struct, runs the module, and
    /// builds the `CallToolResult`. Each tool's typed error is lifted into a
    /// version-aware [`ErrorData`] via [`protocol_error::map`]; a malformed
    /// arguments object is an `INVALID_PARAMS` error; an unknown tool name is a
    /// `METHOD_NOT_FOUND` error. A blank query, an unknown source, or a cursor
    /// mismatch surface as the tool's own protocol error so the client receives
    /// the actionable guidance rather than a panicking server (plan §5).
    ///
    /// `pub(crate)` so the [060] assembled-access-boundary tests
    /// ([`crate::offline_boundaries`]) can drive adversarial inputs through this
    /// exact boundary in-process. It is the public tool boundary the `serve`
    /// handler dispatches; nothing outside the crate can reach it.
    pub(crate) async fn dispatch_call(
        &self,
        request: CallToolRequestParams,
        version: Option<&rmcp::model::ProtocolVersion>,
    ) -> Result<CallToolResponse, ErrorData> {
        let as_of = Instant::from_system_time(std::time::SystemTime::now());
        let args = request.arguments.unwrap_or_default();
        let result = match request.name.as_ref() {
            crate::mcp::list_sources::TOOL_NAME => {
                // No request fields; the response is derived purely from the
                // manifest snapshot, so there is no user-controlled string to cap.
                let resp =
                    crate::mcp::list_sources::response(&self.manifest, as_of, self.threshold)
                        .map_err(|e| bounded_map(e, version))?;
                crate::mcp::list_sources::result(&resp).map_err(|e| bounded_map(e, version))?
            }
            crate::mcp::search_docs::TOOL_NAME => {
                let req =
                    self.parse_args::<crate::mcp::schema::SearchDocsRequest>("search_docs", &args)?;
                // #154: cap the user-controlled strings at the boundary. The query
                // is also bounded by the search layer's byte limit; capping it here
                // rejects an over-long query before it is echoed into any error.
                cap_identifier("query", &req.query, version)?;
                if let Some(source) = &req.source {
                    cap_identifier("source", source, version)?;
                }
                if let Some(cursor) = &req.cursor {
                    cap_identifier("cursor", cursor, version)?;
                }
                let resp =
                    crate::mcp::search_docs::search_indexed(&self.index, &self.manifest, &req)
                        .map_err(|e| bounded_map(e, version))?;
                crate::mcp::search_docs::result(&resp).map_err(|e| bounded_map(e, version))?
            }
            crate::mcp::get_section::TOOL_NAME => {
                let req =
                    self.parse_args::<crate::mcp::schema::GetSectionRequest>("get_section", &args)?;
                cap_identifier("section_id", &req.section_id, version)?;
                if let Some(cursor) = &req.cursor {
                    cap_identifier("cursor", cursor, version)?;
                }
                let resp = crate::mcp::get_section::get_section_indexed(
                    &self.index,
                    &self.manifest,
                    &req,
                    as_of,
                    self.threshold,
                )
                .map_err(|e| bounded_map(e, version))?;
                crate::mcp::get_section::result(&resp).map_err(|e| bounded_map(e, version))?
            }
            crate::mcp::get_api_checklist::TOOL_NAME => {
                let req = self.parse_args::<crate::mcp::schema::GetApiChecklistRequest>(
                    "get_api_checklist",
                    &args,
                )?;
                if let Some(category) = &req.category {
                    cap_identifier("category", category, version)?;
                }
                if let Some(cursor) = &req.cursor {
                    cap_identifier("cursor", cursor, version)?;
                }
                let resp = crate::mcp::get_api_checklist::checklist_indexed(
                    &self.index,
                    &self.manifest,
                    &req,
                )
                .map_err(|e| bounded_map(e, version))?;
                crate::mcp::get_api_checklist::result(&resp).map_err(|e| bounded_map(e, version))?
            }
            crate::mcp::get_command_guidance::TOOL_NAME => {
                let req = self.parse_args::<crate::mcp::schema::GetCommandGuidanceRequest>(
                    "get_command_guidance",
                    &args,
                )?;
                cap_identifier("command", &req.command, version)?;
                if let Some(cursor) = &req.cursor {
                    cap_identifier("cursor", cursor, version)?;
                }
                let resp = crate::mcp::get_command_guidance::get_command_guidance_indexed(
                    &self.index,
                    &self.catalog,
                    &self.manifest,
                    &req,
                    as_of,
                    self.threshold,
                )
                .map_err(|e| bounded_map(e, version))?;
                crate::mcp::get_command_guidance::result(&resp)
                    .map_err(|e| bounded_map(e, version))?
            }
            other => {
                // #154: the unknown-tool name is user-controlled and is echoed in
                // the message, so apply the final serialized-size backstop to the
                // `METHOD_NOT_FOUND` error too — an over-long tool name must not
                // produce an over-cap error response.
                return Err(protocol_error::bound_error(ErrorData::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    format!("unknown tool: {other}"),
                    None,
                )));
            }
        };
        Ok(result.into())
    }

    /// Dispatch a `read_resource` request. The catalog resource returns the
    /// `catalog` resource view as JSON; a command-catalog page URI
    /// (`rust-docs://snapshots/{snapshot}/commands`, with or without a
    /// `?cursor=` continuation) is read by the command-page reader (issue
    /// #199); any other snapshot-scoped section URI is rendered as a
    /// single-section resource. An unknown source or an unavailable section
    /// surfaces as a `RESOURCE_NOT_FOUND` protocol error via the module's own
    /// typed error.
    ///
    /// `pub(crate)` for the same reason as [`dispatch_call`]: the [060]
    /// assembled-access-boundary tests drive a caller-forged resource URI through
    /// this exact boundary to prove a filesystem path, a URL, or a foreign-
    /// snapshot URI is refused before any read.
    pub(crate) async fn dispatch_read(
        &self,
        request: ReadResourceRequestParams,
        version: Option<&rmcp::model::ProtocolVersion>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let as_of = Instant::from_system_time(std::time::SystemTime::now());
        let uri = request.uri;
        // #154: cap the user-controlled resource URI at the boundary so an
        // over-long URI (e.g. a 40,000-character section id embedded in a
        // `rust-docs://…/sections/…` URI) is rejected before it is echoed into a
        // `MalformedUri`/`MismatchedSnapshot` error, which would otherwise be
        // over-cap.
        cap_identifier("uri", &uri, version)?;
        let structured = if uri == crate::mcp::resources::CATALOG_URI {
            let view = crate::mcp::resources::catalog_resource_view(
                &self.manifest,
                &self.catalog,
                None,
                None,
                as_of,
                self.threshold,
            )
            .map_err(|e| bounded_map(e, version))?;
            crate::mcp::resources::catalog_resource_result(&view)
                .map_err(|e| bounded_map(e, version))?
        } else if crate::mcp::resources::is_command_page_uri(&uri) {
            // #199: a command-catalog page URI — the exact URI the catalog
            // resource advertises (and, when truncated, its concrete
            // `?cursor=` continuation) — is read by the command-page reader,
            // which enforces the byte-bounded page and the typed
            // malformed/foreign-cursor and foreign-snapshot rejections.
            let view =
                crate::mcp::resources::read_command_page(&self.catalog, &self.manifest, &uri)
                    .map_err(|e| bounded_map(e, version))?;
            serde_json::to_value(&view).map_err(|e| {
                protocol_error::bound_error(ErrorData::internal_error(
                    format!("encode command-catalog page: {e}"),
                    None,
                ))
            })?
        } else {
            let view = crate::mcp::resources::read_section_resource_indexed(
                &self.index,
                &self.manifest,
                &uri,
                as_of,
                self.threshold,
            )
            .map_err(|e| bounded_map(e, version))?;
            // Render the section view as the resource's JSON payload. The
            // `structured_content` is built the same way the [056] resource
            // layer would, so the catalog resource and the section resource
            // share one JSON shape.
            serde_json::to_value(crate::mcp::schema::SectionResourceView { section: view })
                .map_err(|e| {
                    protocol_error::bound_error(ErrorData::internal_error(
                        format!("encode section resource: {e}"),
                        None,
                    ))
                })?
        };
        let text = serde_json::to_string(&structured).map_err(|e| {
            protocol_error::bound_error(ErrorData::internal_error(
                format!("render resource text: {e}"),
                None,
            ))
        })?;
        Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
            ResourceContents::text(text, uri).with_mime_type("application/json"),
        ])))
    }

    /// Deserialize the `call_tool` arguments object into the tool's typed
    /// request struct, surfacing a malformed object as an `INVALID_PARAMS`
    /// protocol error carrying the failing tool's name.
    fn parse_args<T: for<'de> serde::Deserialize<'de>>(
        &self,
        tool: &str,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<T, ErrorData> {
        // #154: route the malformed-args error through the same final
        // serialized-size backstop as every other error-construction site in
        // `dispatch_call`/`dispatch_read`, so no error response can exceed the
        // cap even if an input cap is bypassed. For a normally-sized error the
        // backstop is a no-op
        // (`protocol_error::bound_error_response_is_a_noop_for_small_errors`).
        serde_json::from_value(serde_json::Value::Object(args.clone())).map_err(|e| {
            protocol_error::bound_error(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                format!("the '{tool}' request arguments could not be parsed: {e}"),
                Some(serde_json::json!({ "tool": tool })),
            ))
        })
    }
}

/// Start the MCP server over the process's real stdio and run until the client
/// disconnects, serving the fixed `manifest` selected at startup.
///
/// This opens the standard input/output as the protocol transport, hands the
/// split halves to a [`DocsServer`] built over the *already-selected* `manifest`
/// ([`DocsServer::with_snapshot`]), and blocks until the connection ends — which
/// for a stdio server happens when the client closes its end (the canonical MCP
/// shutdown trigger), or on a transport error. On a clean disconnect it returns
/// [`Ok`]; on a start/transport failure it returns [`AppError::RuntimeStart`]
/// carrying the cause so the CLI boundary can emit an actionable diagnostic to
/// stderr and exit non-zero rather than panic on external input (plan §5).
///
/// The `manifest` is the one snapshot the process serves for its entire lifetime:
/// the selection happens **once**, in [`serve`], via the same loader the `status`
/// and `inspect` commands use (`plan.md` §5, "keep one snapshot fixed for the
/// process lifetime … no hot reload"). This function never re-selects, so a
/// `sync` that publishes a newer snapshot cannot change a running process.
///
/// Signal-driven shutdown (Ctrl-C) is intentionally not implemented in M1: the
/// stdio transport's read half terminating on EOF is the authoritative
/// end-of-session signal, and wiring an OS signal source is a cross-platform
/// concern left to task [050]/M4. A comment marks the seam.
///
/// [`AppError::RuntimeStart`]: crate::error::AppError::RuntimeStart
pub async fn serve_stdio(manifest: SnapshotManifest) -> AppResult<()> {
    tracing::info!("rust-docs-mcp: starting the stdio MCP runtime");

    // `stdio()` adapts the process's std streams to the async transport. `?`
    // here is fine: transport construction is the one failure this function
    // owns, and a startup error must reach the CLI boundary as a typed value.
    let (reader, writer) = rmcp::transport::stdio();

    // Serve the already-selected, immutable snapshot (not the embedded seed), so
    // a freshly `sync`-ed local corpus is what the client actually reads.
    let server: RunningService<RoleServer, DocsServer> = DocsServer::with_snapshot(manifest)
        .serve((reader, writer))
        .await
        .map_err(|error| {
            AppError::runtime_start("the stdio transport failed to start", Some(Box::new(error)))
        })?;

    // Wait for *natural* end-of-session (transport closure / EOF / error) rather
    // than cancelling a live connection. `waiting()` consumes the running
    // service and resolves when its background task ends; a transport error
    // there is lifted to a startup failure so we never present a crashed
    // runtime as a clean exit.
    match server.waiting().await {
        Ok(reason) => {
            tracing::debug!(?reason, "stdio MCP runtime ended on client disconnect");
            Ok(())
        }
        Err(join_error) => Err(AppError::runtime_start(
            "the stdio MCP runtime task ended unexpectedly",
            Some(Box::new(join_error)),
        )),
    }
}

/// Run the server until a disconnect, and translate the end reason into a
/// process exit code.
///
/// This is the `serve` CLI dispatch entry. It first **selects the fixed runtime
/// snapshot once**, using the same loader the `status` and `inspect` commands
/// use — [`crate::runtime::load_snapshot_embedded`], which prefers a valid local
/// published snapshot (from a prior `sync`) and falls back to the validated
/// snapshot embedded in the binary (`plan.md` §5). The selection is reported on
/// stderr (which corpus is served, and why it fell back) so a successful refresh
/// is observable to the operator. The selected manifest is then handed to
/// [`serve_stdio`], which serves it for the process's entire lifetime — a later
/// `sync` cannot change a running process, only a restart after publication can
/// pick up the new snapshot (the plan's "no hot reload" contract).
///
/// When **no** valid corpus is available (neither a local snapshot nor the
/// embedded bundle validates), the loader returns an actionable
/// [`LoadError`](crate::runtime::LoadError); this is surfaced on stderr and
/// translated into a non-zero exit **without** starting an apparently-healthy
/// empty server (plan §5: "Do not start an apparently healthy empty server").
///
/// [`serve_stdio`] returns typed errors for the CLI boundary; here it folds the
/// outcome into an [`ExitCode`] for `main`, preserving the "non-zero on
/// failure" contract of task [003]'s dispatch.
pub fn serve(data_dir: &Path) -> AppResult<ExitCode> {
    // Select the fixed runtime snapshot ONCE, with the SAME loader `status` and
    // `inspect` use, so the corpus a client reads and the one `status` reports
    // agree for the same data directory. The result is immutable and fixed for
    // the process lifetime: a later `sync` cannot change what a running process
    // serves (plan §5 "no hot reload").
    let snapshot =
        match crate::runtime::load_snapshot_embedded(data_dir, crate::bundled::JSON.as_bytes()) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                // No valid corpus: never start an apparently-healthy empty server.
                // The actionable message directs the operator to `sync`.
                tracing::error!("rust-docs-mcp: serve failed to select a runtime snapshot: {err}");
                return Ok(ExitCode::FAILURE);
            }
        };

    // Report which corpus is being served — and, on a fallback, why — on stderr
    // (diagnostics never touch the stdout-only protocol stream, plan §8/§9).
    match &snapshot.source {
        crate::runtime::SnapshotSource::Local { path } => tracing::info!(
            "rust-docs-mcp: serving the local snapshot {} ({}); run `rust-docs-mcp sync` to refresh",
            snapshot.manifest.body.snapshot_id.as_str(),
            path.display(),
        ),
        crate::runtime::SnapshotSource::Bundle { path } => tracing::info!(
            "rust-docs-mcp: serving the bundled snapshot {} ({})",
            snapshot.manifest.body.snapshot_id.as_str(),
            path.display(),
        ),
        crate::runtime::SnapshotSource::Embedded => match &snapshot.fallback_reason {
            // A local snapshot was present but could not be served, or none was
            // present: the loader records the reason so an operator can tell
            // "no local snapshot present" apart from "present but invalid".
            Some(reason) => tracing::info!(
                "rust-docs-mcp: {reason}; serving the embedded bundled snapshot {}",
                snapshot.manifest.body.snapshot_id.as_str(),
            ),
            None => tracing::info!(
                "rust-docs-mcp: no valid local snapshot; serving the embedded bundled snapshot {}",
                snapshot.manifest.body.snapshot_id.as_str(),
            ),
        },
    }

    run_runtime(serve_stdio(snapshot.manifest))
}

/// Build a multi-threaded async runtime and block on `future` to completion.
///
/// Used on the `serve` CLI dispatch path ([`serve`](crate::mcp::serve) →
/// `main`) so the skeleton runtime is constructed in exactly one place. A
/// construction failure is a startup failure, not a panic — it is mapped to
/// [`AppError::Io`](crate::error::AppError::Io) for the CLI boundary.
fn run_runtime<F>(future: F) -> AppResult<ExitCode>
where
    F: std::future::Future<Output = AppResult<()>>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_io()
        .enable_time()
        .thread_name("rust-docs-mcp")
        .build()
        .map_err(|error| AppError::io("building the async runtime for `serve`", error))?;
    runtime.block_on(future)?;
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// Tests.
//
// Protocol-version negotiation and the clean connect/disconnect lifecycle are
// proven by the *spawned-binary* integration test in `tests/stdio_lifecycle.rs`
// against the real `rust-docs-mcp serve` process over genuine stdio streams —
// the authoritative check for task [005]'s two acceptance criteria.
//
// We deliberately do *not* stand up an in-process rmcp client here: the rmcp
// `RunningService` tasks are `!Send` and bind to a `LocalSpawner`, so exercising
// `ClientConfig::serve_with_lifecycle` requires the exact runtime/scheduler setup
// rmcp uses internally and is not a reliable black-box check from this crate.
// The spawned-binary test instead drives a real client over the wire, which both
// exercises the production path and proves no non-protocol stdout or orphaned
// process. This module keeps only the transport-independent `get_info` assertion.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use rmcp::ServerHandler;

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ProtocolVersion,
        ReadResourceRequestParams, ReadResourceResponse, ResourceContents,
    };
    use serde_json::{Map, Value, json};

    use super::DocsServer;

    /// The handler advertises the `tools` and `resources` capabilities alongside
    /// the server identity, independent of any transport or runtime.
    #[test]
    fn get_info_advertises_identity_and_capabilities() {
        let info = DocsServer::new().get_info();
        assert_eq!(info.server_info.name.as_str(), env!("CARGO_PKG_NAME"));
        assert_eq!(info.server_info.version.as_str(), env!("CARGO_PKG_VERSION"));
        assert!(info.capabilities.tools.is_some());
        assert!(info.capabilities.resources.is_some());
        assert!(info.capabilities.prompts.is_none());
    }

    /// The advertised capability set is *exactly* `tools` + `resources` — no
    /// other capability is advertised (AC2, [058]). This is the "advertise only
    /// what is implemented" invariant ([plan.md](../plan.md) §6): `prompts`,
    /// `completions`, `logging`, `experimental`, and `extensions` must all be
    /// absent so a client does not expect a surface the server never dispatches.
    #[test]
    fn get_info_advertises_exactly_tools_and_resources() {
        let info = DocsServer::new().get_info();
        // Exactly the two surfaces the handler dispatches.
        assert!(
            info.capabilities.tools.is_some(),
            "the handler dispatches the five tools, so `tools` must be advertised"
        );
        assert!(
            info.capabilities.resources.is_some(),
            "the handler dispatches the two catalog/section resources, so `resources` must be advertised"
        );
        // Nothing else is advertised.
        assert!(
            info.capabilities.prompts.is_none(),
            "no prompt surface is implemented; `prompts` must stay unadvertised"
        );
        assert!(
            info.capabilities.completions.is_none(),
            "no completion surface is implemented; `completions` must stay unadvertised"
        );
        assert!(
            info.capabilities.logging.is_none(),
            "no logging surface is implemented; `logging` must stay unadvertised"
        );
        assert!(
            info.capabilities.experimental.is_none(),
            "no experimental surface is implemented; `experimental` must stay unadvertised"
        );
        assert!(
            info.capabilities.extensions.is_none(),
            "no MCP extensions are implemented; `extensions` must stay unadvertised"
        );
    }

    // -----------------------------------------------------------------------
    // AC1 ([059]): concurrent reads do not mix snapshot identities or corrupt
    // responses. The server owns ONE immutable snapshot and its handler futures
    // are `Send`, so the real `LocalSpawner`-backed stdio transport can run many
    // in-flight requests at once. This is proven here at the handler seam — the
    // exact code path `call_tool`/`read_resource` delegate to (`dispatch_call` /
    // `dispatch_read`, which differ from the trait methods only by extracting the
    // negotiated `ProtocolVersion` from the `RequestContext`) — rather than
    // through an in-process rmcp client, which the module docs explain is
    // unavailable (`RunningService` is `!Send`). Transport-level concurrency over
    // the wire is covered by the spawned-binary test in `tests/stdio_mcp.rs`.
    // -----------------------------------------------------------------------

    /// Many concurrent `call_tool` / `read_resource` calls on ONE shared,
    /// immutable `&DocsServer` return byte-for-byte identical results for the
    /// same input and all name the active snapshot — proving no snapshot-identity
    /// mixing and no response corruption under concurrency.
    ///
    /// Each of the five tools and both resource reads is fired `COPIES` times,
    /// all on the same `&server`, and each concurrent result is compared against
    /// the single-threaded result for its own request. Comparing whole results
    /// (not just the snapshot id) is the strongest "no corruption / no mixing"
    /// check: a cross-call mix or a torn read would diverge from the reference.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_reads_share_one_snapshot_without_mixing_or_corruption() {
        let server = DocsServer::new();
        let version = ProtocolVersion::V_2025_11_25;
        // The one identity every concurrent response must carry. Read straight
        // from the snapshot the server serves, so the assertion never hard-codes
        // a corpus-specific id.
        let snapshot_id = server.manifest.body.snapshot_id.as_str();

        // The five tools, each with a distinct, representative request.
        let tool_requests: Vec<CallToolRequestParams> = vec![
            CallToolRequestParams::new("list_sources"),
            CallToolRequestParams::new("search_docs")
                .with_arguments(call_args(&[("query", json!("C-CONV"))])),
            CallToolRequestParams::new("search_docs")
                .with_arguments(call_args(&[("query", json!("Rust")), ("limit", json!(1))])),
            CallToolRequestParams::new("get_section").with_arguments(call_args(&[(
                "section_id",
                json!("api-guidelines/about#rust-api-guidelines"),
            )])),
            CallToolRequestParams::new("get_api_checklist")
                .with_arguments(call_args(&[("category", json!("Naming"))])),
            CallToolRequestParams::new("get_command_guidance")
                .with_arguments(call_args(&[("command", json!("cargo build"))])),
        ];

        // (a) The single-threaded reference for each distinct request. Each
        //     response names the active snapshot — at the top level for
        //     list_sources/search_docs, nested under its sections for the rest —
        //     so every `snapshot_id` the response carries is the active one.
        let refs: Vec<CallToolResult> = futures_util::future::join_all(
            tool_requests
                .iter()
                .map(|req| server.dispatch_call(req.clone(), Some(&version))),
        )
        .await
        .into_iter()
        .map(|r| complete_tool_result(r.expect("the reference tool call succeeds"), "reference"))
        .collect();
        for (i, reference) in refs.iter().enumerate() {
            assert_snapshot_identity(reference, i, snapshot_id);
        }

        // (b) Fire N concurrent calls on the SAME `&server`, cycling through the
        //     distinct requests. Each concurrent result must equal its own
        //     single-threaded reference — the no-corruption / no-mixing proof.
        const COPIES: usize = 8;
        let n = tool_requests.len() * COPIES;
        let results: Vec<CallToolResult> = futures_util::future::join_all((0..n).map(|i| {
            let req = tool_requests[i % tool_requests.len()].clone();
            server.dispatch_call(req, Some(&version))
        }))
        .await
        .into_iter()
        .map(|r| complete_tool_result(r.expect("the concurrent tool call succeeds"), "concurrent"))
        .collect();

        assert_eq!(results.len(), n, "every concurrent call answered");
        for (i, got) in results.iter().enumerate() {
            let kind = i % tool_requests.len();
            // Whole-result equality: no corruption, no cross-call mixing.
            assert_eq!(
                got, &refs[kind],
                "concurrent call {i} (request kind {kind}) must match its single-threaded reference"
            );
            // The snapshot identity is the same across every concurrent call.
            assert_snapshot_identity(got, i, snapshot_id);
        }

        // (c) The catalog and section resource reads are likewise consistent
        //     under concurrency: N concurrent reads, each byte-for-byte equal to
        //     its single-threaded reference and naming the active snapshot.
        let section_uri = format!(
            "rust-docs://snapshots/{snapshot_id}/sections/api-guidelines/about#rust-api-guidelines"
        );
        let resource_requests: Vec<ReadResourceRequestParams> = vec![
            ReadResourceRequestParams::new("rust-docs://catalog"),
            ReadResourceRequestParams::new(&section_uri),
        ];
        let resource_refs: Vec<String> = futures_util::future::join_all(
            resource_requests
                .iter()
                .map(|req| server.dispatch_read(req.clone(), Some(&version))),
        )
        .await
        .into_iter()
        .map(|r| {
            resource_text(
                r.expect("the reference resource read succeeds"),
                "reference",
            )
        })
        .collect();
        for reference in &resource_refs {
            let payload: Value =
                serde_json::from_str(reference).expect("the resource text is JSON");
            assert_snapshot_ids(&payload, "reference resource", snapshot_id);
        }

        let rn = resource_requests.len() * COPIES;
        let resource_results: Vec<String> = futures_util::future::join_all((0..rn).map(|i| {
            let req = resource_requests[i % resource_requests.len()].clone();
            server.dispatch_read(req, Some(&version))
        }))
        .await
        .into_iter()
        .map(|r| {
            resource_text(
                r.expect("the concurrent resource read succeeds"),
                "concurrent",
            )
        })
        .collect();

        for (i, got) in resource_results.iter().enumerate() {
            let kind = i % resource_requests.len();
            assert_eq!(
                got, &resource_refs[kind],
                "concurrent resource read {i} (kind {kind}) must match its reference"
            );
            let payload: Value = serde_json::from_str(got).expect("the resource text is JSON");
            assert_snapshot_ids(
                &payload,
                format!("concurrent resource read {i}"),
                snapshot_id,
            );
        }
    }

    /// AC1 precondition: the handler's request futures are `Send` — the property
    /// that lets the real `LocalSpawner`-backed stdio transport run many
    /// in-flight requests concurrently (exercised over the wire by
    /// `tests/stdio_mcp.rs`). The futures borrow only an immutable, `Sync`
    /// `&DocsServer` plus owned locals, so they are `Send` by construction;
    /// this asserts it at compile time, so a future that ever stopped being
    /// `Send` fails the build rather than silently serialising the transport.
    #[test]
    fn handler_request_futures_are_send() {
        fn assert_send<T: Send>(_: T) {}

        let server = DocsServer::new();
        let version = rmcp::model::ProtocolVersion::V_2025_11_25;
        let call = server.dispatch_call(
            rmcp::model::CallToolRequestParams::new("list_sources"),
            Some(&version),
        );
        let read = server.dispatch_read(
            rmcp::model::ReadResourceRequestParams::new("rust-docs://catalog"),
            Some(&version),
        );
        assert_send(call);
        assert_send(read);
    }

    /// issue #175: the section index is built **once**, at snapshot activation
    /// (`DocsServer::with_snapshot`), and shared across every request — no
    /// request, no cited section, and no continuation page rebuilds it. This is
    /// the regression the issue reports: `get_command_guidance` and `search_docs`
    /// used to call `SectionIndex::build(manifest)` per request (and the catalog
    /// resolver rebuilt it once *per cited section*), so a single multi-section
    /// guidance call was O(corpus) many times over.
    ///
    /// The `#[cfg(test)]` build counter records every index construction on the
    /// current thread. Activation moves it by exactly one; the assertions below
    /// prove that driving ordinary requests, a multi-section guidance path, a
    /// continuation page, and the two resource reads through the shared index
    /// moves it by **zero** — the index is built once per snapshot, not per
    /// request or section. A current-thread runtime keeps every dispatch on the
    /// building thread, so the `thread_local` counter is read back consistently.
    #[tokio::test]
    async fn index_is_built_once_per_snapshot_and_shared_across_requests() {
        use crate::search::SectionIndex;

        SectionIndex::test_reset_build_count();

        // (0) Snapshot activation builds the index exactly once. This is the
        //     single build a long-running server performs for its lifetime.
        let server = DocsServer::new();
        let after_activation = SectionIndex::test_build_count();
        assert_eq!(
            after_activation, 1,
            "snapshot activation must build the section index exactly once"
        );

        let version = ProtocolVersion::V_2025_11_25;

        // (a) An ordinary request through each of the four index-using tools. None
        //     may rebuild the index — each resolves through the shared one.
        let ordinary = [
            CallToolRequestParams::new("list_sources"),
            CallToolRequestParams::new("search_docs")
                .with_arguments(call_args(&[("query", json!("C-CONV"))])),
            CallToolRequestParams::new("get_section").with_arguments(call_args(&[(
                "section_id",
                json!("api-guidelines/about#rust-api-guidelines"),
            )])),
            CallToolRequestParams::new("get_api_checklist")
                .with_arguments(call_args(&[("category", json!("Naming"))])),
        ];
        for req in &ordinary {
            let _ = complete_tool_result(
                server
                    .dispatch_call(req.clone(), Some(&version))
                    .await
                    .expect("the ordinary request succeeds"),
                "ordinary",
            );
            assert_eq!(
                SectionIndex::test_build_count(),
                after_activation,
                "an ordinary request must not rebuild the index"
            );
        }

        // (b) The multi-section guidance path: `cargo build` cites more sub-sections
        //     than one page, so a single lookup resolves several cited sections —
        //     each through the *same* shared index. Repeated lookups still add no
        //     build: the regression was a rebuild per cited section.
        let guidance = CallToolRequestParams::new("get_command_guidance")
            .with_arguments(call_args(&[("command", json!("cargo build"))]));
        for _ in 0..3 {
            let _ = complete_tool_result(
                server
                    .dispatch_call(guidance.clone(), Some(&version))
                    .await
                    .expect("the guidance lookup succeeds"),
                "guidance",
            );
            assert_eq!(
                SectionIndex::test_build_count(),
                after_activation,
                "a multi-section guidance lookup must not rebuild the index per section"
            );
        }

        // (c) A continuation page: page one of a bounded guidance request, then
        //     resume its cursor. Both pages resolve through the shared index, so
        //     neither adds a build. The first page is truncated (the command cites
        //     more sections than the limit), so it carries a real next cursor.
        let page1 = complete_tool_result(
            server
                .dispatch_call(
                    CallToolRequestParams::new("get_command_guidance").with_arguments(call_args(
                        &[("command", json!("cargo build")), ("limit", json!(1))],
                    )),
                    Some(&version),
                )
                .await
                .expect("the guidance first page succeeds"),
            "guidance page one",
        );
        let next_cursor = page1
            .structured_content
            .as_ref()
            .and_then(|v| v.get("next_cursor"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        assert!(
            next_cursor.is_some(),
            "a bounded `cargo build` guidance page is truncated and carries a next cursor"
        );
        let continuation =
            CallToolRequestParams::new("get_command_guidance").with_arguments(call_args(&[
                ("command", json!("cargo build")),
                ("limit", json!(1)),
                ("cursor", json!(next_cursor.as_deref().unwrap())),
            ]));
        let _ = complete_tool_result(
            server
                .dispatch_call(continuation, Some(&version))
                .await
                .expect("the guidance continuation succeeds"),
            "guidance continuation",
        );
        assert_eq!(
            SectionIndex::test_build_count(),
            after_activation,
            "a continuation page must not rebuild the index"
        );

        // (d) The two resource reads share the index too: the catalog view and a
        //     concrete section resource, each resolving through the shared index
        //     (or, for the catalog, no index at all) — neither rebuilds it.
        let section_uri = format!(
            "rust-docs://snapshots/{}/sections/api-guidelines/about#rust-api-guidelines",
            server.manifest.body.snapshot_id,
        );
        for uri in ["rust-docs://catalog", section_uri.as_str()] {
            let _ = resource_text(
                server
                    .dispatch_read(ReadResourceRequestParams::new(uri), Some(&version))
                    .await
                    .expect("the resource read succeeds"),
                "resource",
            );
        }
        assert_eq!(
            SectionIndex::test_build_count(),
            after_activation,
            "a resource read must not rebuild the index"
        );
    }

    #[tokio::test]
    async fn source_freshness_advances_on_a_running_server() {
        use crate::provenance::Instant;
        use std::time::{Duration, SystemTime};

        let mut manifest = crate::bundled::manifest();
        let cutoff = SystemTime::now() + Duration::from_secs(3);
        let last_checked = Instant::from_system_time(cutoff - Duration::from_secs(7 * 86_400));
        manifest.body.sources[0].last_checked =
            Some(crate::model::Timestamp::new(last_checked.to_rfc3339()).unwrap());
        let server = DocsServer::with_snapshot(manifest);

        for expected in ["fresh", "stale"] {
            if expected == "stale" {
                // The threshold is strict and the clock has second precision.
                let wait = (cutoff + Duration::from_secs(1))
                    .duration_since(SystemTime::now())
                    .unwrap_or_default();
                tokio::time::sleep(wait).await;
            }
            let response = server
                .dispatch_call(CallToolRequestParams::new("list_sources"), None)
                .await
                .expect("list sources");
            let result = complete_tool_result(response, "freshness");
            let content = result.structured_content.expect("source catalog");
            assert_eq!(content["sources"][0]["freshness"], expected);
        }
    }

    /// Build a tool-call `arguments` object (`serde_json::Map`) from string to
    /// JSON-value pairs.
    fn call_args(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    /// Unwrap a `CallToolResponse` to its completed `CallToolResult`, panicking
    /// on any MRTR intermediate variant (the five tools never return those).
    fn complete_tool_result(resp: CallToolResponse, ctx: &str) -> CallToolResult {
        match resp {
            CallToolResponse::Complete(result) => result,
            other => panic!("{ctx}: expected a completed tool result, got {other:?}"),
        }
    }

    /// Assert that every `snapshot_id` a tool result names (at the top level or
    /// nested under its sections) is the active snapshot — the "same identity"
    /// half of AC1, independent of which tool produced the result.
    fn assert_snapshot_identity(
        result: &CallToolResult,
        ctx: impl std::fmt::Display,
        expected: &str,
    ) {
        let structured = result
            .structured_content
            .as_ref()
            .unwrap_or_else(|| panic!("{ctx}: the tool result carries no structured content"));
        assert_snapshot_ids(structured, ctx, expected);
    }

    /// Assert that every `snapshot_id` anywhere in `value` equals `expected`, and
    /// that at least one is present (a response that named no snapshot at all
    /// would be a regression this must catch).
    fn assert_snapshot_ids(value: &Value, ctx: impl std::fmt::Display, expected: &str) {
        let ids = collect_snapshot_ids(value);
        assert!(
            !ids.is_empty(),
            "{ctx}: the response names no snapshot at all"
        );
        assert!(
            ids.iter().all(|id| *id == expected),
            "{ctx}: every snapshot id must be the active one {expected:?}, found {ids:?}"
        );
    }

    /// Collect every `snapshot_id` string found anywhere in a JSON tree. Each of
    /// the five tools carries the active snapshot's id — top-level for
    /// list_sources/search_docs, nested under its sections for get_section /
    /// get_api_checklist / get_command_guidance — so the returned set is exactly
    /// the identities the response names.
    fn collect_snapshot_ids(value: &Value) -> Vec<&str> {
        let mut found = Vec::new();
        collect_snapshot_ids_into(value, &mut found);
        found
    }

    fn collect_snapshot_ids_into<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if key == "snapshot_id" {
                        if let Some(id) = child.as_str() {
                            out.push(id);
                        }
                    } else {
                        collect_snapshot_ids_into(child, out);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_snapshot_ids_into(item, out);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }

    /// Extract the single text payload from a completed resource read.
    fn resource_text(resp: ReadResourceResponse, ctx: &str) -> String {
        match resp {
            ReadResourceResponse::Complete(result) => {
                let content = result
                    .contents
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| panic!("{ctx}: the resource read returned no content"));
                match content {
                    ResourceContents::TextResourceContents { text, .. } => text,
                    other => panic!("{ctx}: expected a text resource, got {other:?}"),
                }
            }
            other => panic!("{ctx}: expected a completed resource read, got {other:?}"),
        }
    }
}
