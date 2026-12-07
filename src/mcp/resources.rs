//! [054][M4] — the `rust-docs://catalog` resource and its paginated
//! command-catalog pages, as `rmcp` [`Resource`]s over the [048]
//! [`CatalogResourceView`](crate::mcp::schema::CatalogResourceView) /
//! [`SectionResourceView`](crate::mcp::schema::SectionResourceView) schemas,
//! consuming the [043] command inventory and the [039]–[043] command catalog.
//!
//! # What this module does
//!
//! This is the *Resources* half of `plan.md` §6: the server advertises a catalog
//! resource (`rust-docs://catalog`) and concrete, paginated command-catalog pages,
//! so a caller discovers the available commands and the exact section resources
//! *without inferring their URIs*. It mirrors the five M4 tools
//! ([049]–[053]): a schema-driven resource builder (delegated to
//! [`crate::mcp::schema`]), a core view builder that composes the completed
//! seams, a concise text rendering, and a cap-bounded structured assembly.
//!
//! * **AC1 — the catalog resource advertises the active snapshot and concrete
//!   resource identities.** [`catalog_resource_view`] builds the
//!   [`CatalogResourceView`] the [`catalog_resource`](crate::mcp::schema::catalog_resource)
//!   resource serves: the active snapshot's identity (`snapshot_id`, `corpus_hash`),
//!   the per-source status rows (the same report `list_sources` serves), and —
//!   carried in the [054] additive `resource_uris` field — the concrete,
//!   URI-safe resource identities a caller fetches: the command-catalog page URI
//!   (`rust-docs://snapshots/{snapshot_id}/commands`) and the section resource
//!   URIs (`rust-docs://snapshots/{snapshot_id}/sections/{section_id}`) for the
//!   sections this page's commands cite. The identities come from the catalog's
//!   *own* validated [`SectionId`]s and the snapshot's validated
//!   [`SnapshotId`](crate::model::SnapshotId), never from a caller-supplied path.
//!
//! * **AC2 — the command-catalog pages are bounded, explicit, and complete.** The
//!   page of supported keys is produced by the [043] [`command_inventory`]
//!   stream, bounded by the [037] `Operation::Catalog` /
//!   [`MAX_RESPONSE_BYTES`] cap with an explicit `next_cursor` (a foreign or
//!   malformed cursor is a typed [`CursorError`], rejected — never a wrong page),
//!   and each returned key is projected, via [`CommandCatalog::get`], to a
//!   compact [`CommandEntryView`] (its key, short purpose, and the upstream
//!   section ids it cites as "source references"). Walking every page reproduces
//!   the catalog's full key list in catalog order; a zero-limit request yields an
//!   empty page that still carries its continuation.
//! * **The root frame is bounded on the escaped payload (issue #201).** The
//!   `rust-docs://catalog` wire frame carries the view's *escaped* JSON as
//!   `contents[].text`, so [`catalog_resource_view`] measures that escaped
//!   payload against [`catalog_payload_budget`] and emits the largest prefix of
//!   the inventory page that fits — the continuation and the concrete resource
//!   identities are computed from the entries actually emitted, so the root page
//!   and the dedicated command-page pages stay one lossless stream. Wide entries
//!   are trimmed with a working continuation (discovery stays usable), an
//!   unpageable entry yields a metadata-only success plus the dedicated surface's
//!   bounded [`CommandPageError::EntryTooLarge`], and a metadata-only page that
//!   still cannot fit is a bounded typed error — never an oversized frame.
//!
//! # Design decisions
//!
//! * **Concrete URIs, never inferred (AC1).** The catalog resource *advertises*
//!   the exact `rust-docs://…` URIs a client fetches; it does not map a resource
//!   path onto a filesystem path. The section URIs are built from the catalog's
//!   validated [`SectionId`]s (URI-safe by construction) and the snapshot's
//!   validated [`SnapshotId`], so no caller-supplied string is ever joined into a
//!   path. A test asserts every advertised section URI names a section the
//!   catalog actually cites, and a source scan asserts the module touches no
//!   filesystem, process, or network primitive.
//! * **The command-catalog page carries compact entries.** Each page's
//!   [`CommandEntryView`]s carry only the key, the short purpose, and the cited
//!   upstream section ids — the "short purposes + source references" of AC2. The
//!   full guidance (documented syntax, examples, prerequisites, compatibility, and
//!   the separately-labeled effect notes) is the [`get_command_guidance`](crate::mcp::get_command_guidance)
//!   tool's job; the catalog page keeps the discovery surface small and bounded.
//! * **Errors are typed and leak-free.** The only fallible steps are the snapshot
//!   serialisation for the content hash (an operational [`AppError`]) and the
//!   continuation cursor (a [`CursorError`], mapped to [`AppError`] at this layer
//!   and to a version-aware `INVALID_PARAMS` by the [048] `ProtocolError`
//!   contract at the handler). No message carries an internal path or backtrace.
//! * **Total, pure, and offline.** [`catalog_resource_view`] returns a typed
//!   error (never panics) and a fixed catalog plus snapshot plus injected
//!   `as_of` / threshold yield a fixed page; the module imports no process /
//!   filesystem / network primitive, so a caller discovers documentation without
//!   the server touching the outside world.
//!
//! # How it is wired
//!
//! Mirroring the five tools, this exposes the [`catalog_resource()`] /
//! [`section_resource_from_uri()`] builders (the catalog delegated to
//! [`crate::mcp::schema`], the section built from a canonical snapshot-bound URI
//! so a discovered resource is always readable — issue #172) for
//! [`rmcp::ServerHandler::list_resources`], the [`catalog_resource_view`] core
//! read, a [`render_catalog`] text summary, and the cap-bounded
//! [`catalog_resource_result`] assembly. The wired [048] `ServerHandler`
//! dispatch consumes them when a client lists or reads the catalog resource.

use rmcp::model::Resource;
#[cfg(test)]
use rmcp::model::{CallToolResult, ContentBlock};

use crate::commands::{CommandCatalog, command_inventory};
use crate::error::AppError;
use crate::mcp::protocol_error::{ErrorClass, MAX_IDENTIFIER_BYTES, ProtocolError};
#[cfg(test)]
use crate::mcp::schema::SectionResourceView;
use crate::mcp::schema::{
    CatalogResourceView, CommandEntryView, CommandPageView, SectionView, SourceStatusView,
};
use crate::model::{SectionId, SnapshotId, SnapshotManifest};
use crate::pagination::{
    CatalogCursor, CursorError, FilterKey, MAX_RESPONSE_BYTES, Operation, verify_catalog_cursor,
};
use crate::provenance::{Instant, StaleThreshold};
use crate::reads::ReadError;
use crate::search::SectionIndex;
use crate::status::{SourceStatus, build_report};
use serde::Serialize;
use serde_json::{Value, json};
use std::fmt;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Resource URIs + builders
// ---------------------------------------------------------------------------

/// The stable URI of the catalog resource a client discovers first.
pub const CATALOG_URI: &str = "rust-docs://catalog";

/// Build the concrete, readable [`Resource`] descriptor for a canonical section
/// resource URI — the identity [`list_resources`](crate::mcp::DocsServer) advertises
/// on discovery.
///
/// This is the concrete counterpart of the [054] catalog resource. The bug fixed
/// by issue #172 was that discovery advertised an *unbound template*
/// (`rust-docs://section/{id}`) that no [`read_section_resource`] could satisfy —
/// the template string is not a section id the snapshot carries. Every URI this
/// builder is handed is already a canonical, concrete
/// `rust-docs://snapshots/{snapshot_id}/sections/{section_id}` (the producer
/// [`section_uri`] and the consumer [`parse_section_resource_uri`] share the one
/// [`SECTION_RESOURCE_PREFIX`]), so the URI the server *advertises* is exactly the
/// URI it *reads*: a client that discovers it can read it. The `application/json`
/// MIME type and the fixed name/title/description mirror the catalog resource so
/// the discovery surface is uniform. No caller-supplied string is ever joined into
/// a path — the URI is produced from the snapshot's validated ids.
pub fn section_resource_from_uri(uri: &str) -> Resource {
    Resource::new(uri.to_string(), "section")
        .with_title("Documentation section")
        .with_description(
            "One documentation section by id, with its body, heading breadcrumb, \
             and provenance. Served as JSON from the active snapshot.",
        )
        .with_mime_type("application/json")
}

/// Build the concrete command-catalog page URI for `snapshot_id`,
/// `rust-docs://snapshots/{snapshot_id}/commands`.
///
/// `snapshot_id` is a validated [`SnapshotId`](crate::model::SnapshotId) and so is
/// URI-safe; the result is a concrete resource identity a client fetches, never an
/// inferred one.
pub fn command_page_uri(snapshot_id: &str) -> String {
    format!("rust-docs://snapshots/{snapshot_id}/commands")
}

/// The canonical prefix of a section resource URI:
/// `rust-docs://snapshots/{snapshot_id}/sections/{section_id}`.
///
/// A single shared prefix keeps the [`section_uri`] producer and the
/// [`parse_section_resource_uri`] consumer in agreement on the exact canonical
/// form ([055], resolving [054]'s F-054-2): a section resource is always named
/// under the active snapshot, never a bare `rust-docs://section/<id>`. The
/// snapshot id is a validated [`SnapshotId`](crate::model::SnapshotId) (URI-safe,
/// so it carries no `/`), and the section id is a validated
/// [`SectionId`](crate::model::SectionId) whose only raw `/` is the source
/// separator — so the three structural `/`s in the form are unambiguous.
pub const SECTION_RESOURCE_PREFIX: &str = "rust-docs://snapshots/";

/// Build the concrete section resource URI for `snapshot_id` / `section_id`,
/// `rust-docs://snapshots/{snapshot_id}/sections/{section_id}`.
///
/// Both `snapshot_id` and `section_id` are validated, URI-safe ids
/// ([`SnapshotId`](crate::model::SnapshotId) /
/// [`SectionId::as_str`](crate::model::SectionId::as_str)), so the result is
/// URI-safe by construction. The `section_id` is always drawn from the catalog's
/// own cited sections, never a caller-supplied path. The builder shares the
/// [`SECTION_RESOURCE_PREFIX`] the parser enforces, so a produced URI always
/// round-trips through [`parse_section_resource_uri`].
pub fn section_uri(snapshot_id: &str, section_id: &str) -> String {
    format!("{SECTION_RESOURCE_PREFIX}{snapshot_id}/sections/{section_id}")
}

// ---------------------------------------------------------------------------
// Section resources ([055]): immutable reads + paginated discovery
// ---------------------------------------------------------------------------

/// The error a section-resource read or discovery surfaces. Every variant maps
/// through the [048] [`ProtocolError`] contract to a version-aware error code
/// without leaking an internal path or the raw client token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SectionResourceError {
    /// The URI is not of the exact canonical form
    /// `rust-docs://snapshots/{snapshot_id}/sections/{section_id}` — a missing
    /// prefix, a non-`sections` segment, or an id that does not parse. Maps to
    /// `INVALID_PARAMS`.
    MalformedUri { uri: String },
    /// The URI names a snapshot other than the one the manifest serves. Maps to
    /// `INVALID_PARAMS`.
    MismatchedSnapshot { uri: String },
    /// The section id parses but is absent from the active snapshot. Maps to
    /// `RESOURCE_NOT_FOUND` (pre-2026-07-28), upgraded to `INVALID_PARAMS` by the
    /// version-aware contract for a newer peer — the same mapping `get_section`
    /// ([051]) uses, so a resource read and a tool read fail identically.
    UnknownSection { section_id: String },
}

impl fmt::Display for SectionResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedUri { uri } => write!(
                f,
                "'{}' is not a canonical section resource URI; expected \
                 {}{{snapshot}}/sections/{{section_id}}",
                uri, SECTION_RESOURCE_PREFIX
            ),
            Self::MismatchedSnapshot { uri } => write!(
                f,
                "section resource URI '{}' names a snapshot other than the active one",
                uri
            ),
            Self::UnknownSection { section_id } => write!(
                f,
                "section '{section_id}' is not in this snapshot; list the available \
                 sections with `list_sources`, `search_docs`, or the catalog resource"
            ),
        }
    }
}

impl std::error::Error for SectionResourceError {}

impl ProtocolError for SectionResourceError {
    fn error_class(&self) -> ErrorClass {
        match self {
            Self::MalformedUri { .. } | Self::MismatchedSnapshot { .. } => {
                ErrorClass::InvalidParams
            }
            Self::UnknownSection { .. } => ErrorClass::ResourceNotFound,
        }
    }

    fn message(&self) -> String {
        self.to_string()
    }

    fn data(&self) -> Option<Value> {
        match self {
            Self::MalformedUri { uri } => Some(json!({ "uri": uri.clone() })),
            Self::MismatchedSnapshot { uri } => Some(json!({ "uri": uri.clone() })),
            Self::UnknownSection { section_id } => {
                Some(json!({ "section_id": section_id.clone() }))
            }
        }
    }
}

/// Parse a canonical section resource URI into its `(snapshot_id, section_id)`
/// components, enforcing the exact form `rust-docs://snapshots/{snapshot}/sections/{id}`.
///
/// This is the consumer half of [054]'s F-054-2 canonicalization: it rejects
/// anything not of the canonical form without touching the filesystem — a missing
/// or extra prefix, a non-`sections` segment, a path-traversal id, or an
/// id that fails the [`SectionId`] / [`SnapshotId`] grammar is a
/// [`SectionResourceError::MalformedUri`] (`INVALID_PARAMS`), never a fabricated
/// read. Because the snapshot id is URI-safe (no `/`) and the section id's only
/// raw `/` is its source separator, the three structural `/`s are unambiguous:
/// the first ends the snapshot, the second opens `sections/`, and the rest is
/// the section id.
pub fn parse_section_resource_uri(
    uri: &str,
) -> Result<(SnapshotId, SectionId), SectionResourceError> {
    fn malformed(uri: &str) -> SectionResourceError {
        SectionResourceError::MalformedUri {
            uri: uri.to_string(),
        }
    }
    // 1. The exact prefix. A bare `rust-docs://section/…` or a filesystem path
    //    fails here — the form is always snapshot-scoped.
    let rest = uri
        .strip_prefix(SECTION_RESOURCE_PREFIX)
        .ok_or_else(|| malformed(uri))?;
    // 2. The snapshot id is URI-safe (no `/`), so the first `/` ends it.
    let (snapshot_part, tail) = rest.split_once('/').ok_or_else(|| malformed(uri))?;
    let snapshot_id = SnapshotId::from_str(snapshot_part).map_err(|_| malformed(uri))?;
    // 3. The remainder is exactly `sections/{section_id}`; any other segment (a
    //    second path component, a `commands` segment, …) is not the form.
    let section_part = tail
        .strip_prefix("sections/")
        .ok_or_else(|| malformed(uri))?;
    // 4. The section id must parse through its grammar, which rejects a literal
    //    `/` after the source separator (the path-traversal guard) and an
    //    incomplete percent-escape.
    let section_id = SectionId::from_str(section_part).map_err(|_| malformed(uri))?;
    Ok((snapshot_id, section_id))
}

/// Read a section resource by its canonical URI, serving the identical
/// [`SectionView`] the `get_section` tool ([051]) serves for the same section
/// (AC1: resource reads and tool reads agree on content and provenance).
///
/// The read composes the [036] section read and the [051] [`view_from`]
/// projection (`crate::mcp::get_section::view_from`), so the resource serves
/// *exactly* the view the tool produces — no second, drifting derivation. It
/// first parses the canonical URI ([`parse_section_resource_uri`]) and rejects a
/// URI naming a snapshot other than the one `manifest` serves
/// ([`SectionResourceError::MismatchedSnapshot`]); a section the snapshot does
/// not carry is [`SectionResourceError::UnknownSection`]. No filesystem, process,
/// or network is touched.
///
/// `as_of` / `threshold` feed the [036] read's freshness verdict, passed through
/// verbatim — the read never invents a freshness.
#[cfg(test)]
pub fn read_section_resource(
    manifest: &SnapshotManifest,
    uri: &str,
    as_of: Instant,
    threshold: StaleThreshold,
) -> Result<SectionView, SectionResourceError> {
    // issue #175: build the index per call so this self-contained contract holds;
    // a long-running server reuses its own index via `read_section_resource_indexed`.
    let index = SectionIndex::build(manifest);
    read_section_resource_indexed(&index, manifest, uri, as_of, threshold)
}

/// The shared-index counterpart of [`read_section_resource`]: resolve the URI,
/// then read the section **through a pre-built [`SectionIndex`]** instead of
/// building it per request (issue #175). The URI parse, the foreign-snapshot
/// guard, and the [`SectionResourceError`] mapping are identical to the per-call
/// path; only the section resolution reuses the caller's index.
pub fn read_section_resource_indexed(
    index: &SectionIndex,
    manifest: &SnapshotManifest,
    uri: &str,
    as_of: Instant,
    threshold: StaleThreshold,
) -> Result<SectionView, SectionResourceError> {
    let (snapshot_id, section_id) = parse_section_resource_uri(uri)?;

    // A section resource is named under the snapshot the manifest serves; a URI
    // naming another snapshot is a mismatch, not a read. The mismatch is checked
    // *before* any read, so a foreign-snapshot URI never resolves.
    if snapshot_id != manifest.body.snapshot_id {
        return Err(SectionResourceError::MismatchedSnapshot {
            uri: uri.to_string(),
        });
    }

    // Read the full record through the [036] section read and project it through
    // the [051] `view_from` seam, so the resource serves the identical `SectionView`
    // the tool does (AC1). A not-found / not-well-formed id maps to the same
    // not-found the tool maps — never a fabricated section.
    let read =
        match crate::reads::get_section_indexed(index, manifest, &section_id, as_of, threshold) {
            Ok(read) => read,
            Err(ReadError::UnknownSection(id)) => {
                return Err(SectionResourceError::UnknownSection {
                    section_id: id.as_str().to_string(),
                });
            }
            // `UnknownCategory` and `DanglingExplanation` are checklist-read errors
            // only; a section read yields `UnknownSection` on a miss. Keep the read
            // total and panic-free by mapping any other variant to the same not-found.
            Err(_) => {
                return Err(SectionResourceError::UnknownSection {
                    section_id: section_id.as_str().to_string(),
                });
            }
        };

    Ok(crate::mcp::get_section::view_from(&read))
}

/// Assemble the final `rmcp` [`CallToolResult`] for a section-resource read: a
/// human-readable text block plus the structured [`SectionResourceView`]
/// payload, with a defensive cap check mirroring the tool `result` assemblers.
#[cfg(test)]
pub fn section_resource_result(view: &SectionView) -> Result<CallToolResult, AppError> {
    let structured = serde_json::to_value(SectionResourceView {
        section: view.clone(),
    })
    .map_err(|e| {
        AppError::runtime_start(
            "encode section resource structured output",
            Some(Box::new(e)),
        )
    })?;

    let text = render_section_resource(view);
    let structured_bytes = serde_json::to_string(&structured)
        .map_err(|e| {
            AppError::runtime_start(
                "measure section resource structured output",
                Some(Box::new(e)),
            )
        })?
        .len();

    // Defensive cap check: the section body is already bounded by the [037] cap
    // upstream of any over-cap path, so a well-formed read fits; this is the
    // safety net.
    let byte_len = structured_bytes.max(text.len());
    if byte_len > MAX_RESPONSE_BYTES {
        return Err(AppError::runtime_start(
            format!(
                "section resource ({byte_len} bytes) exceeds the {MAX_RESPONSE_BYTES}-byte \
                 response cap"
            ),
            None,
        ));
    }

    let mut call = CallToolResult::success(vec![ContentBlock::text(text)]);
    call.structured_content = Some(structured);
    Ok(call)
}

/// Render a section-resource read as a concise, human-readable text block that
/// agrees with the structured [`SectionResourceView`] payload: the section
/// identity, its source, the canonical URL, the freshness verdict, and the body.
#[cfg(test)]
fn render_section_resource(view: &SectionView) -> String {
    let mut lines = Vec::with_capacity(8 + view.citations.len());
    lines.push(format!(
        "section {} ({} · snapshot {} · freshness {})",
        view.id, view.doc_title, view.snapshot_id, view.freshness
    ));
    if !view.heading_path.is_empty() {
        lines.push(format!("  heading: {}", view.heading_path.join(" › ")));
    }
    lines.push(format!("  source: {}", view.source));
    if !view.canonical_url.is_empty() {
        lines.push(format!("  canonical: {}", view.canonical_url));
    }
    if !view.citations.is_empty() {
        lines.push("  citations:".to_string());
        for citation in &view.citations {
            lines.push(format!(
                "  ↳ {}",
                citation.note.as_deref().unwrap_or_default()
            ));
        }
    }
    lines.push(format!("  body:\n{}", view.body));
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Section-resource discovery ([055] AC2): paginated listing of section URIs
// ---------------------------------------------------------------------------

/// One cap-bounded page of the section-resource discovery: the concrete section
/// resource URIs (`rust-docs://snapshots/{snapshot}/sections/{id}`) on the page,
/// in a deterministic order, with an explicit continuation.
///
/// Mirrors the [043] [`crate::commands::CommandInventory`] the catalog resource
/// serves, but over the snapshot's section ids instead of the command catalog's
/// keys, so a caller discovers every section resource across pages rather than
/// receiving one silent full dump. The page is snapshot-bound (its
/// [`crate::pagination::Cursor`] binds the active snapshot, so a cursor minted
/// under another snapshot or operation is a [`CursorError::Mismatch`]) and
/// bounded on two counts a caller cannot bypass: the item `limit` (via the shared
/// [`crate::pagination::clamp_query_limit`]) and the [`MAX_RESPONSE_BYTES`] cap
/// measured on the complete serialized page. A non-final page carries an explicit
/// `next_cursor` that resumes after the last returned URI; a final page carries
/// `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionResourceInventory {
    /// The snapshot the inventory was served under (the cursor's binding).
    pub snapshot_id: SnapshotId,
    /// The section resource URIs returned on this page, in deterministic order.
    pub uris: Vec<String>,
    /// The number of URIs returned (`== uris.len()`).
    pub returned: usize,
    /// Whether more URIs follow that this page did not return.
    pub truncated: bool,
    /// The cursor to resume this exact stream, or `None` when this is the last
    /// page.
    pub next_cursor: Option<String>,
}

impl SectionResourceInventory {
    /// The complete serialized size of this page in bytes — the measurement AC2
    /// enforces: every page this seam produces is `<=` [`MAX_RESPONSE_BYTES`].
    #[cfg(test)]
    pub fn serialized_bytes(&self) -> usize {
        section_resource_page_bytes(
            self.snapshot_id.as_str(),
            &self.uris,
            self.truncated,
            self.next_cursor.as_deref(),
        )
    }
}

/// The exact serialized page envelope [`section_resource_inventory`] bounds —
/// mirroring the `[043]` `SerializedInventoryPage` discipline (snapshot identity,
/// operation, counts, truncation flag, next cursor, and the URIs in full) so the
/// cap is measured on the complete response a server would send, not on the URIs
/// alone.
#[derive(Serialize)]
struct SerializedSectionResourcePage {
    snapshot_id: String,
    operation: crate::pagination::Operation,
    returned: usize,
    truncated: bool,
    next_cursor: Option<String>,
    uris: Vec<String>,
}

/// The complete serialized byte length of a section-resource page holding `uris`,
/// the way AC2 measures it — over the whole JSON a server would send. On the
/// (impossible) serialization failure the page is treated as over the cap so the
/// caller never lets an unmeasured page through.
fn section_resource_page_bytes(
    snapshot_id: &str,
    uris: &[String],
    truncated: bool,
    next_cursor: Option<&str>,
) -> usize {
    use crate::pagination::Operation;
    let page = SerializedSectionResourcePage {
        snapshot_id: snapshot_id.to_string(),
        operation: Operation::Catalog,
        returned: uris.len(),
        truncated,
        next_cursor: next_cursor.map(str::to_string),
        uris: uris.to_vec(),
    };
    serde_json::to_vec(&page)
        .map(|bytes| bytes.len())
        .unwrap_or(MAX_RESPONSE_BYTES + 1)
}

/// Serve a cap-bounded, snapshot-bound page of the section-resource discovery —
/// the paginated "resource discovery" of `plan.md` §6 / §11 for section
/// resources.
///
/// The URIs come from the snapshot's own [`Section`]s (each a validated
/// [`SectionId`], so URI-safe by construction) and are paged under the `[037]`
/// [`crate::pagination::Cursor`] / [`CursorError`] / [`crate::pagination::FilterKey`]
/// / [`MAX_RESPONSE_BYTES`] primitives,
/// bound to `Operation::Catalog` with a `sections` filter (disjoint from the
/// command-catalog page, which uses the `all` filter) and the active snapshot, so
/// a caller walks every section resource across pages with an explicit
/// continuation rather than receiving a silent full dump. A cursor minted under
/// another operation / filter / snapshot is a [`CursorError::Mismatch`]; a
/// malformed token is [`CursorError::Malformed`] — never a panic, never a wrong
/// page. Both surface as a typed `INVALID_PARAMS` through
/// [`impl ProtocolError for CursorError`], the [054] F-054-1 fix.
///
/// Total and pure: it returns a typed [`CursorError`] (never panics) and a fixed
/// snapshot plus `limit` plus cursor yield a fixed page. It touches no network, no
/// filesystem, and no process.
pub fn section_resource_inventory(
    manifest: &SnapshotManifest,
    limit: Option<usize>,
    cursor: Option<&str>,
) -> Result<SectionResourceInventory, CursorError> {
    use crate::pagination::{Cursor, FilterKey, Operation, clamp_query_limit};

    let snapshot_id = manifest.body.snapshot_id.clone();
    let op = Operation::Catalog;
    // A `sections` filter disjoint from the command-catalog page's `all` filter,
    // so a cursor from one stream never resumes the other.
    let filter = FilterKey::category("sections");

    // AC2: resume from a cursor this layer minted, rejecting a foreign / malformed
    // one; `None` is the first page (offset 0). The typed `CursorError` is the
    // F-054-1 fix — a mismatch is a `INVALID_PARAMS` through the contract, not a
    // lossy `INTERNAL_ERROR`.
    let start = match cursor {
        None => 0,
        Some(token) => {
            let cursor = Cursor::from_token(token)?;
            // Query-less operation (the command-catalog stream); no query binding.
            cursor.verify(op, &filter, None, &snapshot_id)?
        }
    };

    // Deterministic order: the snapshot's section ids sorted by their URI-safe
    // identity, so two builds of the same snapshot yield the same page sequence.
    let mut ids: Vec<SectionId> = manifest
        .body
        .sections
        .iter()
        .map(|s| s.id.clone())
        .collect();
    // `SectionId` is out of scope to derive `Ord`, so sort by its URI-safe
    // string identity — a deterministic, total order over the string form.
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let remaining = ids.get(start..).unwrap_or(&[]);
    // The item count: default and clamp via the shared [037] rule so the
    // discovery and the [038] request agree. `0` yields an empty page; a request
    // above the cap is clamped to the cap.
    let count_limit = clamp_query_limit(limit);

    // Greedily fill URIs until the complete serialized page would exceed the cap,
    // stopping short of the URI that would push it over — never silently dropping
    // it. This mirrors `[043]` `command_inventory`'s cap discipline over the URI
    // stream (whose items are too small to page through `Item` directly).
    let mut chosen: Vec<String> = Vec::with_capacity(count_limit.min(remaining.len()));
    let mut k = 0;
    while k < remaining.len() && chosen.len() < count_limit {
        let would_truncate = (k + 1) < remaining.len();
        let next_cursor = if would_truncate {
            Some(Cursor::mint(op, &filter, None, &snapshot_id, start + k + 1).to_token())
        } else {
            None
        };
        let mut candidate = chosen.clone();
        candidate.push(section_uri(snapshot_id.as_str(), remaining[k].as_str()));
        if section_resource_page_bytes(
            snapshot_id.as_str(),
            &candidate,
            would_truncate,
            next_cursor.as_deref(),
        ) > MAX_RESPONSE_BYTES
        {
            break; // this URI would exceed the cap; stop here
        }
        chosen = candidate;
        k += 1;
    }

    let truncated = k < remaining.len();
    let next_cursor = if truncated {
        Some(Cursor::mint(op, &filter, None, &snapshot_id, start + k).to_token())
    } else {
        None
    };

    Ok(SectionResourceInventory {
        snapshot_id,
        // `returned` is a copy of the length; compute it before `chosen` is
        // moved into `uris`.
        returned: chosen.len(),
        uris: chosen,
        truncated,
        next_cursor,
    })
}

// ---------------------------------------------------------------------------
// View projection
// ---------------------------------------------------------------------------

/// Map a per-source [`SourceStatus`] to its [`SourceStatusView`].
///
/// Delegates to [`crate::mcp::list_sources::view_from`] — the single canonical
/// projection — so the catalog's source view and `list_sources` can never drift
/// apart ([174]: keep the catalog's view consistent with `list_sources`).
fn source_view_from(status: &SourceStatus) -> SourceStatusView {
    crate::mcp::list_sources::view_from(status)
}

/// Project a [039]–[043] [`CommandEntry`](crate::model::CommandEntry) onto a
/// compact catalog [`CommandEntryView`]: the key, the short purpose, and the
/// upstream section ids it cites (the "source references" of AC2). The full
/// guidance (documented syntax, examples, prerequisites, compatibility, and the
/// separately-labeled effect notes) is left empty — the [048] view's
/// `skip_serializing_if = "Vec::is_empty"` omits them, so the discovery surface
/// stays small and bounded; that content is the
/// [`get_command_guidance`](crate::mcp::get_command_guidance) tool's job.
fn catalog_entry_view_from(entry: &crate::model::CommandEntry) -> CommandEntryView {
    CommandEntryView {
        key: entry.key.to_string(),
        purpose: entry.purpose.clone(),
        upstream_sections: entry
            .upstream_sections
            .iter()
            .map(|section| section.as_str().to_string())
            .collect(),
        syntax: Vec::new(),
        examples: Vec::new(),
        prerequisites: Vec::new(),
        compatibility: Vec::new(),
        effect_notes: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// The catalog resource view (AC1 + AC2)
// ---------------------------------------------------------------------------

/// Build the [`CatalogResourceView`] the [`catalog_resource()`] resource serves
/// for the active snapshot: the snapshot identity, the per-source status rows, the
/// paginated command-catalog page, the concrete `resource_uris`, and the
/// pagination state.
///
/// This composes the completed seams in dependency order:
///
/// 1. **The snapshot + sources** — [`build_report`] (the same per-source
///    freshness `list_sources` serves) yields the source status rows and the
///    snapshot identity; [`corpus_hash`] yields the corpus content hash.
/// 2. **The command-catalog page (AC2)** — [`command_inventory`] pages the
///    catalog's supported keys under `Operation::Catalog` /
///    [`MAX_RESPONSE_BYTES`], resuming after `cursor` and rejecting a foreign or
///    malformed one as a typed [`CursorError`] (mapped to [`AppError`] here, then
///    to `INVALID_PARAMS` by the [048] `ProtocolError` contract).
/// 3. **The compact entries** — each key on the page is projected, via
///    [`CommandCatalog::get`], to a compact [`CommandEntryView`].
/// 4. **The frame-bounded root page (issue #201)** — the wire frame carries the
///    view's *escaped* JSON as `contents[].text`, so this layer measures that
///    escaped payload against [`catalog_payload_budget`] and emits the largest
///    prefix of the inventory page that fits. The concrete resource identities
///    and the continuation are computed from the entries *actually emitted*:
///    `resource_uris` advertises the command-catalog page URI plus the section
///    URIs the emitted entries cite (deduplicated, in order), and the
///    continuation is minted at the offset where the emitted prefix ended, so
///    the dedicated command-page reader resumes exactly where the root stops.
///
/// # Boundary behavior (issue #201)
///
/// The root page is bounded on the *escaped* payload the frame actually
/// carries, so the complete serialized frame always stays under
/// [`MAX_RESPONSE_BYTES`]:
///
/// * **Entries are trimmed, never silently dropped.** Wide entries shrink the
///   page to the largest prefix that fits; the continuation points at the next
///   unemitted entry, and the shortened page still carries the full source
///   metadata and working resource links, so discovery stays usable.
/// * **No entry fits, but the metadata does** (e.g. a single command whose
///   purpose alone overflows the budget): the root page is a bounded *success*
///   carrying the snapshot metadata and the first dedicated command-page URI —
///   a client can still discover the catalog. The dedicated surface then gives
///   the explicit bounded rejection for the unpageable entry
///   ([`CommandPageError::EntryTooLarge`]); whenever the root page is
///   truncated, a followable continuation exists, so the command stream can
///   never stall without an explicit terminal signal.
/// * **Even the metadata cannot fit:** a bounded, typed [`AppError`] — never an
///   oversized frame.
///
/// # Frame budget and the request id (issue #205)
///
/// `id_wire_bytes` is the exact serialized size of the echoed request `id` the
/// codec will carry on the wire. It is subtracted from the payload budget so the
/// complete root frame — skeleton, echoed id, and escaped payload — stays under
/// [`MAX_RESPONSE_BYTES`] even for a long or escape-dense string id. `0`
/// reproduces the pre-#205 accounting (no id to account for).
///
/// # Errors
///
/// Returns an [`AppError`] when the active snapshot cannot be serialised for its
/// content hash, when the continuation cursor is malformed or mismatched (a
/// typed [`CursorError`] mapped here), when even the metadata-only root page
/// exceeds the response budget, or when the concrete continuation URI would
/// exceed the identifier cap and cannot be advertised readably (issue #206's
/// publish-time guard — the message carries the byte counts only, never the raw
/// snapshot id).
pub fn catalog_resource_view(
    manifest: &SnapshotManifest,
    catalog: &CommandCatalog,
    limit: Option<usize>,
    cursor: Option<&str>,
    as_of: Instant,
    threshold: StaleThreshold,
    id_wire_bytes: usize,
) -> Result<CatalogResourceView, AppError> {
    // 1. The snapshot identity, the corpus hash, and the per-source status rows.
    let report = build_report(manifest, as_of, threshold);
    let corpus_hash = corpus_hash(manifest)?;
    let sources: Vec<SourceStatusView> = report.sources.iter().map(source_view_from).collect();

    // 2. The paginated command-catalog page. A foreign / malformed cursor is a
    //    typed `CursorError`, mapped to an `AppError` at this layer (the
    //    version-aware `INVALID_PARAMS` is the [048] `ProtocolError` contract's
    //    job at the handler).
    let inventory =
        command_inventory(catalog, manifest, limit, cursor).map_err(cursor_to_app_error)?;

    // 3. Project each returned key to a compact catalog entry. A key drawn from
    //    `catalog.keys()` always resolves through `catalog.get` (the same entries
    //    back both), so `ok()` filters only the impossible, keeping this total.
    let commands: Vec<CommandEntryView> = inventory
        .keys
        .iter()
        .filter_map(|key| catalog.get(key).ok())
        .map(catalog_entry_view_from)
        .collect();

    // 4. The frame-budget-aware root page (issue #201): the wire frame carries
    //    the view's *escaped* JSON as `contents[].text`, so measure that
    //    escaped payload and emit the largest prefix of the inventory page
    //    that fits the catalog payload budget. The concrete resource
    //    identities and the continuation are computed from the entries
    //    *actually emitted* — never from the wider inventory page — so the
    //    dedicated command-page reader resumes exactly where the root stops.
    let total_keys = catalog.keys().len();
    let budget = catalog_payload_budget(id_wire_bytes);
    let mut emitted = commands.len();
    let mut view = root_catalog_view(
        &report.snapshot_id,
        &corpus_hash,
        &sources,
        &commands[..emitted],
        inventory.start,
        total_keys,
    );
    while emitted > 0 && catalog_payload_bytes(&view) > budget {
        emitted -= 1;
        view = root_catalog_view(
            &report.snapshot_id,
            &corpus_hash,
            &sources,
            &commands[..emitted],
            inventory.start,
            total_keys,
        );
    }
    if catalog_payload_bytes(&view) > budget {
        // Even the metadata-only root page exceeds the budget: the mandatory
        // content cannot fit any frame, so surface a bounded, typed rejection
        // instead of an oversized frame (issue #201's boundary behavior).
        let byte_len = catalog_payload_bytes(&view);
        return Err(AppError::runtime_start(
            format!(
                "catalog resource ({byte_len} bytes) exceeds the \
                 {MAX_RESPONSE_BYTES}-byte response cap once the \
                 {ROOT_CATALOG_ENVELOPE_BYTES}-byte frame envelope is accounted \
                 for"
            ),
            None,
        ));
    }

    // 5. The publish-time guard (issue #206): the concrete continuation URI is
    //    measured against the identifier cap before it is advertised. A root
    //    page whose continuation would exceed the cap is never published — the
    //    same server would reject the link on read — so the read surfaces a
    //    bounded, typed rejection instead. The message carries the byte counts
    //    only, never the raw snapshot id or the over-cap URI.
    if let Some(uri) = view.next_page_uri.as_deref()
        && uri.len() > MAX_IDENTIFIER_BYTES
    {
        return Err(AppError::runtime_start(
            format!(
                "catalog resource continuation URI would be {} bytes \
                 (snapshot id {} bytes), over the {MAX_IDENTIFIER_BYTES}-byte \
                 identifier cap; the catalog cannot advertise a readable \
                 continuation",
                uri.len(),
                report.snapshot_id.as_str().len()
            ),
            None,
        ));
    }

    Ok(view)
}

/// Build the root [`CatalogResourceView`] for the `commands` emitted from the
/// catalog key stream's `start` offset — the frame-budget-aware root page of
/// issue #201.
///
/// The concrete resource identities and the continuation are computed from the
/// entries *actually emitted*, never from the wider inventory page:
/// `resource_uris` advertises the command-catalog page URI plus the section
/// URIs the emitted entries cite (deduplicated, in order), and when keys
/// follow the emitted prefix the continuation is minted at
/// `start + commands.len()` — the exact offset the dedicated command-page
/// reader ([`read_command_page`]) resumes from — so following the advertised
/// `next_page_uri` reproduces the full ordered inventory with no skips,
/// duplicates, or repeats. Total and pure: no filesystem, no process, no
/// network.
fn root_catalog_view(
    snapshot_id: &SnapshotId,
    corpus_hash: &str,
    sources: &[SourceStatusView],
    commands: &[CommandEntryView],
    start: usize,
    total_keys: usize,
) -> CatalogResourceView {
    // 1. The concrete resource identities (AC1): the command-catalog page URI,
    //    then the section URIs the emitted commands cite, deduplicated in
    //    order.
    let mut resource_uris: Vec<String> = vec![command_page_uri(snapshot_id.as_str())];
    for entry in commands {
        for section in &entry.upstream_sections {
            let uri = section_uri(snapshot_id.as_str(), section);
            if !resource_uris.contains(&uri) {
                resource_uris.push(uri);
            }
        }
    }

    // 2. The continuation: minted whenever keys follow the emitted prefix, at
    //    the offset where the prefix ended. It is the compact continuation
    //    (issue #206): the URI path already carries the snapshot binding, so
    //    the token no longer duplicates a kilobyte-long snapshot id twice. It
    //    reuses the same [`Operation::Catalog`] / [`FilterKey::all`] /
    //    no-query binding the command-page reader verifies (the snapshot
    //    binding is checked from the URI path before the token parses), so the
    //    two discovery surfaces and the reader can never drift apart.
    let more_follow = start.saturating_add(commands.len()) < total_keys;
    let (next_cursor, next_page_uri) = if more_follow {
        let token = CatalogCursor::mint(
            Operation::Catalog,
            &FilterKey::all(),
            None,
            start + commands.len(),
        )
        .to_token();
        (
            Some(token.clone()),
            Some(command_page_uri_continuation(snapshot_id.as_str(), &token)),
        )
    } else {
        (None, None)
    };

    CatalogResourceView {
        snapshot_id: snapshot_id.as_str().to_string(),
        corpus_hash: corpus_hash.to_string(),
        sources: sources.to_vec(),
        commands: commands.to_vec(),
        resource_uris,
        next_cursor,
        next_page_uri,
        truncated: more_follow,
    }
}

/// Map a [`CursorError`] to an [`AppError`] at the catalog-resource layer.
///
/// The message is fixed and actionable — it names the remedy (start a fresh
/// request) and carries no internal path or the raw client token — so no leak
/// can escape through this mapping. The version-aware `INVALID_PARAMS` code is
/// the [048] `ProtocolError` contract's responsibility at the handler.
fn cursor_to_app_error(_err: CursorError) -> AppError {
    AppError::runtime_start(
        "a malformed or mismatched continuation cursor was supplied; start a fresh request",
        None,
    )
}

/// The corpus content hash — a deterministic FNV-1a over the serialised,
/// validated snapshot. The active snapshot always serialises (every field is a
/// serialisable, validated type), so a failure here is an operational error, not
/// a logic bug. Mirrors [`crate::mcp::list_sources`].
fn corpus_hash(manifest: &SnapshotManifest) -> Result<String, AppError> {
    let bytes = manifest.to_json_string().map_err(|e| {
        AppError::runtime_start(
            "serialise active snapshot for catalog resource content hash",
            Some(Box::new(e)),
        )
    })?;
    Ok(crate::model::CorpusHash::compute(bytes.as_bytes())
        .as_str()
        .to_string())
}

// ---------------------------------------------------------------------------
// Assembly: text + cap-bounded structured result
// ---------------------------------------------------------------------------

/// Render a concise, human-readable summary of a [`CatalogResourceView`] that
/// agrees with the structured payload: the snapshot identity, the source count,
/// the command keys on the page, and the advertised resource identities.
///
/// The catalog is small, so the text is well under the response cap; the
/// [`catalog_resource_result`] function enforces that bound on both forms.
pub fn render_catalog(view: &CatalogResourceView) -> String {
    let mut lines = Vec::with_capacity(6 + view.commands.len() + view.resource_uris.len());
    lines.push(format!(
        "catalog — snapshot {}, corpus {}, {} source{}, {} command{} on this page",
        view.snapshot_id,
        view.corpus_hash,
        view.sources.len(),
        if view.sources.len() == 1 { "" } else { "s" },
        view.commands.len(),
        if view.commands.len() == 1 { "" } else { "s" },
    ));
    if !view.commands.is_empty() {
        for entry in &view.commands {
            lines.push(format!("  - {} — {}", entry.key, entry.purpose));
        }
    }
    lines.push(format!(
        "resource identities: {}",
        view.resource_uris.join(", ")
    ));
    if view.truncated {
        lines.push(format!(
            "  (truncated; resume with next_cursor: {})",
            view.next_cursor.as_deref().unwrap_or("?")
        ));
    }
    lines.join("\n")
}

/// Assemble the structured, cap-bounded catalog resource payload: the full
/// [`CatalogResourceView`] serialised to JSON (for structured-capable clients),
/// with its [`render_catalog`] text as the compact companion. The binding
/// measurement is the *escaped* payload the wire frame carries — the structured
/// JSON serialised, then its JSON-string escape (the exact bytes
/// `contents[].text` carries), measured against [`catalog_payload_budget`] —
/// so the assembled frame always stays under [`MAX_RESPONSE_BYTES`] (issue
/// #201); the rendered text is guarded against the raw cap as a secondary
/// check. An over-budget page is a typed [`AppError`] — a defensive safety net,
/// since [`catalog_resource_view`] already bounds every page it emits.
///
/// # Frame budget and the request id (issue #205)
///
/// `id_wire_bytes` is the exact serialized size of the echoed request `id`; it
/// is subtracted from the catalog payload budget so the assembled frame stays
/// under [`MAX_RESPONSE_BYTES`] for a long or escape-dense string id too. `0`
/// reproduces the pre-#205 accounting.
///
/// Returns the structured JSON `Value`; the text rendering is the compact
/// companion a human or older client reads.
///
/// # Errors
///
/// Returns [`AppError::RuntimeStart`] when the escaped payload exceeds the
/// catalog payload budget, when the rendered text exceeds the response cap, or
/// when serialisation fails.
pub fn catalog_resource_result(
    view: &CatalogResourceView,
    id_wire_bytes: usize,
) -> Result<serde_json::Value, AppError> {
    let structured = serde_json::to_value(view).map_err(|e| {
        AppError::runtime_start(
            "encode catalog resource structured output",
            Some(Box::new(e)),
        )
    })?;
    // The binding measurement (issue #201): the escaped payload — the same
    // measurement [`catalog_payload_bytes`] applies to the view. A
    // serialisation failure is the over-budget pattern: the frame cannot be
    // measured, so it must be rejected.
    let escaped = match serde_json::to_string(&structured) {
        Ok(level1) => serde_json::to_string(&level1)
            .map(|text| text.len())
            .unwrap_or(MAX_RESPONSE_BYTES + 1),
        Err(_) => MAX_RESPONSE_BYTES + 1,
    };
    let text = render_catalog(view);
    if escaped > catalog_payload_budget(id_wire_bytes) {
        return Err(AppError::runtime_start(
            format!(
                "catalog resource ({escaped} bytes) exceeds the \
                 {MAX_RESPONSE_BYTES}-byte response cap once the \
                 {ROOT_CATALOG_ENVELOPE_BYTES}-byte frame envelope is accounted \
                 for"
            ),
            None,
        ));
    }
    if text.len() > MAX_RESPONSE_BYTES {
        return Err(AppError::runtime_start(
            format!(
                "catalog resource ({} bytes) exceeds the \
                 {MAX_RESPONSE_BYTES}-byte response cap",
                text.len()
            ),
            None,
        ));
    }
    Ok(structured)
}

// ---------------------------------------------------------------------------
// Command-catalog pages (issue #199): a concrete, readable, byte-bounded,
// URI-paginable resource the client can actually fetch
// ---------------------------------------------------------------------------

/// The fixed, conservative overhead the command-page wire frame carries beyond
/// the JSON payload, *independent of the request id*: the JSON-RPC/`contents`
/// skeleton, the `application/json` MIME type, the frame newline, and the echoed
/// request URI. The echoed URI is capped at [`MAX_IDENTIFIER_BYTES`] by the
/// handler boundary's identifier cap before this read runs, and the URI parser's
/// charset gate ([`parse_command_page_uri`]) rejects every character whose JSON
/// escaping would expand it — a Cc control character, a `"`, or a `\` — before
/// the read runs, so every URI that reaches this point escapes to itself and
/// contributes at most [`MAX_IDENTIFIER_BYTES`] bytes. The echoed request `id`
/// is a *separate*, variable term accounted by [`command_page_payload_budget`]
/// (issue #205), not part of this fixed envelope. Subtracting this envelope and
/// the id's wire bytes from [`MAX_RESPONSE_BYTES`] yields the payload budget
/// every candidate page is measured against, so a page that fits the budget
/// keeps the complete serialized frame under the cap.
const COMMAND_PAGE_ENVELOPE_BYTES: usize = 256 + MAX_IDENTIFIER_BYTES;

/// The conservative floor a request id must leave for *any* catalog reply
/// (issue #205): the largest fixed frame envelope this surface carries,
/// [`COMMAND_PAGE_ENVELOPE_BYTES`]. The handler's frame-floor gate refuses a
/// request whose echoed id leaves less than this much room for a minimal,
/// correctly-correlated reply within [`MAX_RESPONSE_BYTES`], so the gate and the
/// command-page budget share one threshold. An id whose wire bytes plus this
/// floor exceed the cap can never yield a compliant frame, whatever the payload.
pub(crate) const FRAME_FLOOR_BYTES: usize = COMMAND_PAGE_ENVELOPE_BYTES;

/// The payload budget every candidate command page is measured against: the
/// full [`MAX_RESPONSE_BYTES`] cap minus the fixed [`COMMAND_PAGE_ENVELOPE_BYTES`]
/// overhead *and* the echoed request id's wire bytes (issue #205). The codec
/// echoes the request `id` into every frame, so a long or escape-dense string id
/// consumes payload room the page entries would otherwise have; subtracting
/// `id_wire_bytes` keeps the complete serialized frame under the cap. `0`
/// reproduces the pre-#205 accounting (no id to account for). `saturating_sub`
/// keeps this total if the cap ever shrinks below the envelope plus id (a zero
/// budget then rejects every candidate, never panics).
fn command_page_payload_budget(id_wire_bytes: usize) -> usize {
    MAX_RESPONSE_BYTES.saturating_sub(COMMAND_PAGE_ENVELOPE_BYTES.saturating_add(id_wire_bytes))
}

/// The fixed, conservative overhead the root catalog's wire frame carries
/// beyond the escaped payload, *independent of the request id* (issue #201):
/// the JSON-RPC/`contents` skeleton, the fixed 19-byte `rust-docs://catalog`
/// URI, the `application/json` MIME type, and the frame newline. Unlike the
/// command-page surface there is **no identifier-echo term**: the root route is
/// matched by the fixed [`CATALOG_URI`] literal (exact-match routing), so the
/// echoed URI is the constant 19-byte string and never a caller-supplied
/// identifier. The echoed request `id` is a *separate*, variable term accounted
/// by [`catalog_payload_budget`] (issue #205) — before #205 this envelope
/// conservatively folded the id in as "a JSON number", but a string (or
/// escaped) id can far exceed that, so the id's wire bytes are now subtracted
/// explicitly. 256 bytes is conservative for the skeleton alone.
const ROOT_CATALOG_ENVELOPE_BYTES: usize = 256;

/// The payload budget the root catalog page is measured against: the full
/// [`MAX_RESPONSE_BYTES`] cap minus the fixed [`ROOT_CATALOG_ENVELOPE_BYTES`]
/// overhead *and* the echoed request id's wire bytes (issue #205). The codec
/// echoes the request `id` into every frame, so a long or escape-dense string id
/// consumes payload room the catalog entries would otherwise have; subtracting
/// `id_wire_bytes` keeps the complete serialized frame under the cap. `0`
/// reproduces the pre-#205 accounting (no id to account for). Every candidate
/// root page is measured on its *escaped* payload — the exact bytes
/// `contents[].text` carries on the wire (issue #201) — so a page that fits
/// this budget keeps the complete serialized frame under the cap.
/// `saturating_sub` keeps this total if the cap ever shrinks below the envelope
/// plus id (a zero budget then rejects every candidate, never panics).
fn catalog_payload_budget(id_wire_bytes: usize) -> usize {
    MAX_RESPONSE_BYTES.saturating_sub(ROOT_CATALOG_ENVELOPE_BYTES.saturating_add(id_wire_bytes))
}

/// Measure the payload a [`CatalogResourceView`] contributes to the wire frame:
/// the view's compact JSON serialisation, then its JSON-string escape (the
/// exact bytes `contents[].text` carries on the wire) — the same measurement
/// [`command_page_payload_bytes`] applies to the command-page surface. A
/// serialisation failure is the over-cap pattern — the frame cannot be
/// measured, so it must be rejected — mirroring the inventory page measurement.
fn catalog_payload_bytes(view: &CatalogResourceView) -> usize {
    match serde_json::to_string(view) {
        Ok(text) => serde_json::to_string(&text)
            .map(|escaped| escaped.len())
            .unwrap_or(MAX_RESPONSE_BYTES + 1),
        Err(_) => MAX_RESPONSE_BYTES + 1,
    }
}

/// The RFC 3986 unreserved byte set: the characters a percent-encoded component
/// may carry raw. Shared by [`percent_encode`] (which passes them through) and
/// [`is_percent_encoded_component`] (which accepts them raw in a query value).
const URI_UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";

/// Percent-encode a cursor token for a URI query component.
///
/// Every byte outside the RFC 3986 unreserved set ([`URI_UNRESERVED`]) becomes
/// `%XX` (uppercase hex). Byte-level, so a multi-byte UTF-8 character encodes
/// as its UTF-8 bytes. The inverse of [`percent_decode`]: a token encoded here
/// always round-trips through the command-page URI's `?cursor=` component.
fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if URI_UNRESERVED.contains(&byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

/// Whether `value` is a well-formed percent-encoded query component: every byte
/// is RFC 3986 unreserved ([`URI_UNRESERVED`]) or a `%XX` escape with two
/// ASCII hex digits (either case — matching [`percent_decode`]'s `to_digit(16)`
/// leniency).
///
/// The raw-value gate (issue #206) runs on the raw component *before*
/// percent-decoding: a raw ASCII space, tab, `+`, or any other character
/// outside the unreserved set (and not percent-encoded) is rejected here, so
/// the server never accepts — and never echoes back — a continuation link
/// whose raw form a client could not reproduce verbatim. The charset gate
/// upstream already rejects the characters JSON escaping would expand; this
/// gate closes the remaining raw-value surface (a raw space is escaping-neutral
/// but still not a valid encoded component).
fn is_percent_encoded_component(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                // A complete, well-formed escape: `%` plus two ASCII hex digits.
                if i + 2 >= bytes.len() {
                    return false;
                }
                if !bytes[i + 1].is_ascii_hexdigit() || !bytes[i + 2].is_ascii_hexdigit() {
                    return false;
                }
                i += 3;
            }
            b if URI_UNRESERVED.contains(&b) => i += 1,
            _ => return false,
        }
    }
    true
}

/// Percent-decode a URI query component.
///
/// Strict about `%XX` escapes (each must be a valid hex-digit pair — `to_digit`
/// parses only ASCII hex digits) and lenient about raw characters: the caller's
/// [`is_percent_encoded_component`] gate has already rejected every raw
/// character outside the RFC 3986 unreserved set, so a raw character surviving
/// it is unreserved and cannot grow the echoed URI past the envelope
/// arithmetic. A non-UTF-8 decode result is [`None`]: the caller reports a
/// typed malformed URI, never a panic.
fn percent_decode(input: &str) -> Option<String> {
    let mut bytes: Vec<u8> = Vec::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let hi = chars.next()?.to_digit(16)?;
        let lo = chars.next()?.to_digit(16)?;
        bytes.push((hi * 16 + lo) as u8);
    }
    String::from_utf8(bytes).ok()
}

/// Build the concrete next-page URI: the command-catalog page URI carrying
/// `token` as a percent-encoded `?cursor=` component.
///
/// The token is the very continuation the catalog resource's own inventory
/// minted for this page (the same [`Operation::Catalog`](crate::pagination::Operation) /
/// [`FilterKey::all`](crate::pagination::FilterKey) / no-query / snapshot
/// binding [`read_command_page`] verifies), so the two discovery surfaces and
/// the reader can never drift apart. The concrete encoded URI is what the
/// publish-time guard (issue #206) measures before it is advertised: a
/// continuation whose full form would exceed the identifier cap is never
/// published — the read surfaces the bounded
/// [`CommandPageError::ContinuationUriTooLarge`] instead.
fn command_page_uri_continuation(snapshot_id: &str, token: &str) -> String {
    format!(
        "{}?cursor={}",
        command_page_uri(snapshot_id),
        percent_encode(token)
    )
}

/// Whether `uri` is a command-catalog page URI — with or without a `?cursor=`
/// continuation — the coarse routing predicate [`DocsServer::dispatch_read`]
/// uses to send `…/commands` URIs to the command-page reader instead of the
/// section parser.
///
/// This is deliberately coarse: [`parse_command_page_uri`] is the sole
/// authority on the full grammar, so a malformed query on a `commands` base
/// still routes here and receives a precise [`CommandPageError::MalformedUri`]
/// rather than the section parser's generic rejection.
pub fn is_command_page_uri(uri: &str) -> bool {
    let Some(rest) = uri.strip_prefix(SECTION_RESOURCE_PREFIX) else {
        return false;
    };
    let Some((_snapshot_id, tail)) = rest.split_once('/') else {
        return false;
    };
    tail == "commands" || tail.starts_with("commands?") || tail.starts_with("commands#")
}

/// A parsed command-catalog page URI: the snapshot it names, plus the optional
/// continuation token (already percent-decoded).
struct CommandPageUri {
    snapshot_id: SnapshotId,
    cursor_token: Option<String>,
}

/// Parse a command-catalog page URI, enforcing the exact form
/// `rust-docs://snapshots/{snapshot}/commands[?cursor=<percent-encoded-token>]`.
///
/// Rejections (all [`CommandPageError::MalformedUri`], never a panic): a
/// character the charset gate rejects — a Cc control character
/// ([`char::is_control`]) or a `"`/`\` that JSON escaping would expand (the
/// #200 F-1 gate, so the echoed URI always escapes to itself); a missing or
/// extra prefix; a snapshot id that fails the [`SnapshotId`] grammar; any base
/// segment other than `commands` (including an extra path segment); a `#`
/// fragment anywhere; a second `?`; a `&`-joined pair (a duplicate `cursor`
/// key is a duplicate pair); a missing `=`; a key other than `cursor`; an
/// empty value; a raw value character outside the RFC 3986 unreserved set and
/// not percent-encoded (a raw space, tab, `+`, … — the #206 value gate, so the
/// server never accepts a continuation link its own grammar would not
/// reproduce); an invalid percent-escape; a non-UTF-8 decode result; an empty
/// decoded token.
///
/// The snapshot binding and the cursor are *not* checked here:
/// [`read_command_page`] checks the snapshot binding first, then the cursor,
/// so a foreign snapshot is reported as a mismatch rather than as a cursor
/// problem.
fn parse_command_page_uri(uri: &str) -> Result<CommandPageUri, CommandPageError> {
    fn malformed(uri: &str) -> CommandPageError {
        CommandPageError::MalformedUri {
            uri: uri.to_string(),
        }
    }
    // 0. The charset gate (#200 F-1): every character of an accepted URI must
    //    JSON-escape to itself, or the echoed-URI term of the envelope
    //    arithmetic ([`COMMAND_PAGE_ENVELOPE_BYTES`]) would be unsound —
    //    serde_json expands a C0 control to a short or `\u00XX` escape (up to
    //    six bytes) and a `"`/`\` to two. The gate rejects the whole
    //    [`char::is_control`] set (the C0/C1 control characters) plus those
    //    two; a server-issued command-page URI never carries any of them (its
    //    token is fully percent-encoded), so the gate rejects only crafted
    //    input. A raw space is escaping-neutral here (it cannot grow the
    //    echoed URI past the cap), so this gate lets it through; the #206
    //    value gate (step 4) rejects it in the query value, so a
    //    continuation link a client could not reproduce verbatim is never
    //    accepted.
    if uri.chars().any(|c| c.is_control() || c == '"' || c == '\\') {
        return Err(malformed(uri));
    }
    // 1. A fragment is never part of a resource URI this server reads.
    if uri.contains('#') {
        return Err(malformed(uri));
    }
    // 2. The exact prefix; the snapshot id is URI-safe (no `/`), so the first
    //    `/` ends it.
    let rest = uri
        .strip_prefix(SECTION_RESOURCE_PREFIX)
        .ok_or_else(|| malformed(uri))?;
    let (snapshot_part, tail) = rest.split_once('/').ok_or_else(|| malformed(uri))?;
    let snapshot_id = SnapshotId::from_str(snapshot_part).map_err(|_| malformed(uri))?;
    // 3. The base segment is exactly `commands`, optionally carrying a
    //    `?cursor=` query. Any other tail (a second path segment, a
    //    `sections/` segment, …) is not the form.
    let (base, query) = match tail.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (tail, None),
    };
    if base != "commands" {
        return Err(malformed(uri));
    }
    // 4. The query is exactly one `cursor=<percent-encoded-token>` pair: no
    //    second `?`, no `&`-joined pair, a non-empty value that is a
    //    well-formed percent-encoded component (the #206 raw-value gate: a
    //    raw space, tab, `+`, or any other character outside the RFC 3986
    //    unreserved set — checked on the raw component *before* decoding) and
    //    decodes strictly to a non-empty token.
    let cursor_token = match query {
        None => None,
        Some(query) => {
            if query.contains('?') || query.contains('&') {
                return Err(malformed(uri));
            }
            let (key, value) = query.split_once('=').ok_or_else(|| malformed(uri))?;
            if key != "cursor" || value.is_empty() {
                return Err(malformed(uri));
            }
            if !is_percent_encoded_component(value) {
                return Err(malformed(uri));
            }
            let token = percent_decode(value).ok_or_else(|| malformed(uri))?;
            if token.is_empty() {
                return Err(malformed(uri));
            }
            Some(token)
        }
    };
    Ok(CommandPageUri {
        snapshot_id,
        cursor_token,
    })
}

/// The error a command-catalog page read surfaces. Every variant maps through
/// the [048] [`ProtocolError`] contract to a version-aware error code without
/// leaking an internal path or the raw client token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPageError {
    /// The URI is not of the exact canonical form
    /// `rust-docs://snapshots/{snapshot}/commands[?cursor=<token>]` — a
    /// character the charset gate rejects (a Cc control character, a
    /// `"`, or a `\`), a missing or extra prefix, a non-`commands` segment, a
    /// fragment, a second `?`, a duplicate or unknown query key, a missing
    /// `=`, an empty value, an invalid percent-escape, or a non-UTF-8 decode.
    /// Maps to `INVALID_PARAMS`.
    MalformedUri { uri: String },
    /// The URI names a snapshot other than the one the manifest serves. Maps
    /// to `INVALID_PARAMS`.
    MismatchedSnapshot { uri: String },
    /// The continuation token is malformed (not a well-formed cursor of this
    /// build's version) or bound to another operation/filter/snapshot. Maps
    /// to `INVALID_PARAMS` through [`CursorError`]'s own class.
    Cursor(CursorError),
    /// The catalog's first entry exceeds the single-page payload budget: no
    /// page can carry it, and an empty page would repeat forever. A bounded,
    /// typed rejection (never a silent drop, never an empty repeated page).
    /// Maps to `INTERNAL_ERROR` — an operational condition of the corpus, not
    /// caller input.
    EntryTooLarge { key: String },
    /// The page's concrete continuation URI exceeds the identifier cap
    /// ([`MAX_IDENTIFIER_BYTES`](crate::mcp::protocol_error::MAX_IDENTIFIER_BYTES)):
    /// publishing it would advertise a link the same server rejects on read
    /// (issue #206). The bounded, typed rejection at the deliberate
    /// documented boundary — carried as the two byte counts only, never the
    /// raw snapshot id or the URI. Maps to `INTERNAL_ERROR` — an operational
    /// condition of a stored snapshot, not caller input.
    ContinuationUriTooLarge {
        uri_bytes: usize,
        snapshot_id_bytes: usize,
    },
}

impl fmt::Display for CommandPageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedUri { uri } => write!(
                f,
                "'{}' is not a canonical command-catalog page URI; expected \
                 {}{{snapshot}}/commands[?cursor=<token>]",
                uri, SECTION_RESOURCE_PREFIX
            ),
            Self::MismatchedSnapshot { uri } => write!(
                f,
                "command-catalog page URI '{}' names a snapshot other than the active one",
                uri
            ),
            Self::Cursor(err) => write!(f, "{err}"),
            // The key is server-controlled (drawn from the snapshot's own
            // catalog, never from caller input), so echoing it is safe; the
            // message carries no purpose text and no internal path.
            Self::EntryTooLarge { key } => write!(
                f,
                "command-catalog entry '{key}' exceeds the single-page payload budget; \
                 the catalog cannot be enumerated under the {MAX_RESPONSE_BYTES}-byte \
                 response cap"
            ),
            // The byte counts only: neither the raw snapshot id nor the
            // over-cap URI is echoed (the id can be kilobytes, and the URI
            // itself is the artifact being rejected).
            Self::ContinuationUriTooLarge {
                uri_bytes,
                snapshot_id_bytes,
            } => write!(
                f,
                "command-catalog continuation URI would be {uri_bytes} bytes \
                 (snapshot id {snapshot_id_bytes} bytes), over the \
                 {MAX_IDENTIFIER_BYTES}-byte identifier cap; the page cannot advertise \
                 a readable continuation"
            ),
        }
    }
}

impl std::error::Error for CommandPageError {}

impl ProtocolError for CommandPageError {
    fn error_class(&self) -> ErrorClass {
        match self {
            Self::MalformedUri { .. } | Self::MismatchedSnapshot { .. } => {
                ErrorClass::InvalidParams
            }
            Self::Cursor(err) => err.error_class(),
            Self::EntryTooLarge { .. } | Self::ContinuationUriTooLarge { .. } => {
                ErrorClass::Internal
            }
        }
    }

    fn message(&self) -> String {
        match self {
            Self::MalformedUri { .. } | Self::MismatchedSnapshot { .. } => self.to_string(),
            Self::Cursor(err) => err.message(),
            Self::EntryTooLarge { .. } | Self::ContinuationUriTooLarge { .. } => self.to_string(),
        }
    }

    fn data(&self) -> Option<Value> {
        match self {
            Self::MalformedUri { uri } => Some(json!({ "uri": uri.clone() })),
            Self::MismatchedSnapshot { uri } => Some(json!({ "uri": uri.clone() })),
            Self::Cursor(err) => err.data(),
            Self::EntryTooLarge { key } => Some(json!({ "key": key.clone() })),
            Self::ContinuationUriTooLarge {
                uri_bytes,
                snapshot_id_bytes,
            } => Some(json!({
                "uri_bytes": uri_bytes,
                "snapshot_id_bytes": snapshot_id_bytes,
            })),
        }
    }
}

/// Measure the payload a [`CommandPageView`] contributes to the wire frame:
/// the view's compact JSON serialisation, then its JSON-string escape (the
/// exact bytes `contents[].text` carries on the wire). A serialisation failure
/// is the over-cap pattern — the frame cannot be measured, so it must be
/// rejected — mirroring the inventory page measurement.
fn command_page_payload_bytes(view: &CommandPageView) -> usize {
    match serde_json::to_string(view) {
        Ok(text) => serde_json::to_string(&text)
            .map(|escaped| escaped.len())
            .unwrap_or(MAX_RESPONSE_BYTES + 1),
        Err(_) => MAX_RESPONSE_BYTES + 1,
    }
}

/// Read a command-catalog page by its URI: the exact canonical form
/// `rust-docs://snapshots/{snapshot}/commands[?cursor=<token>]`, served as a
/// [`CommandPageView`].
///
/// This is the reader that closes issue #199's gap: the catalog resource
/// advertises the command-catalog URI (and, when its page is truncated, the
/// concrete `?cursor=` continuation URI), and this function is the exact read
/// those URIs name. The page is filled greedily in catalog order until the
/// next entry would push the measured payload — the view's escaped JSON,
/// measured against the envelope-subtracted [`MAX_RESPONSE_BYTES`] budget —
/// over the cap: an entry is never silently dropped, and an empty repeated
/// page is never returned. A single entry that cannot fit any page yields the
/// bounded [`CommandPageError::EntryTooLarge`].
///
/// The continuation is verified against the same binding the catalog
/// resource's own inventory mints ([`Operation::Catalog`] /
/// [`FilterKey::all`] / no query / the active snapshot): a foreign or
/// malformed cursor is a typed [`CommandPageError::Cursor`], and a URI naming
/// a foreign snapshot is [`CommandPageError::MismatchedSnapshot`]. Both the
/// compact continuation this reader mints and the pre-#206 full-form cursor
/// parse through the shared [`verify_catalog_cursor`] helper, so producer and
/// reader enforce one length and query-encoding contract. Total and
/// pure: no filesystem, no process, no network.
///
/// # Continuation URI cap (issue #206)
///
/// The concrete `?cursor=` continuation URI is measured against the
/// identifier cap before publication: a page that would advertise an
/// over-cap link yields the bounded [`CommandPageError::ContinuationUriTooLarge`]
/// instead — a successful response never advertises a link this same session
/// would reject.
///
/// # Frame budget and the request id (issue #205)
///
/// `id_wire_bytes` is the exact serialized size of the echoed request `id`; it
/// is subtracted from the page payload budget so the complete command-page frame
/// stays under [`MAX_RESPONSE_BYTES`] for a long or escape-dense string id too.
/// `0` reproduces the pre-#205 accounting.
pub fn read_command_page(
    catalog: &CommandCatalog,
    manifest: &SnapshotManifest,
    uri: &str,
    id_wire_bytes: usize,
) -> Result<CommandPageView, CommandPageError> {
    // 1. The form: the exact canonical grammar, or a typed malformed URI.
    let parsed = parse_command_page_uri(uri)?;
    // 2. The snapshot binding is checked before any cursor parsing, so a
    //    foreign snapshot is reported as a mismatch, never as a cursor
    //    problem.
    let snapshot_id = &manifest.body.snapshot_id;
    if parsed.snapshot_id != *snapshot_id {
        return Err(CommandPageError::MismatchedSnapshot {
            uri: uri.to_string(),
        });
    }
    // 3. The continuation: a well-formed token, verified against the same
    //    operation/filter/query/snapshot binding the catalog resource mints.
    //    The shared dual-parse helper (issue #206) reads both the compact
    //    continuation this reader itself mints and the pre-#206 full-form
    //    cursor, still accepted for compatibility.
    let start = match parsed.cursor_token.as_deref() {
        None => 0,
        Some(token) => {
            verify_catalog_cursor(token, snapshot_id).map_err(CommandPageError::Cursor)?
        }
    };

    // 4. The byte-bounded greedy page. Entries fill in catalog order until the
    //    next entry would push the measured payload over the budget. The
    //    candidate page for entry `k` carries a continuation at
    //    `start + k + 1` when more entries follow, so the last accepted
    //    candidate *is* the returned page: in the break path its continuation
    //    points at the entry that did not fit, and in the exhaustion path the
    //    final candidate is the terminal form (no continuation fields, which
    //    are strictly smaller than the truncated candidate, so a candidate
    //    that fits guarantees the terminal form fits).
    let all = catalog.keys();
    let remaining: &[String] = all.get(start..).unwrap_or(&[]);
    let budget = command_page_payload_budget(id_wire_bytes);
    let mut chosen: Vec<CommandEntryView> = Vec::new();
    let mut truncated = false;
    let mut next_cursor: Option<String> = None;
    let mut next_page_uri: Option<String> = None;
    let mut k = 0;
    while k < remaining.len() {
        // Keys come from `catalog.keys()`, so they always resolve through
        // `catalog.get` (the same entries back both); the `break` keeps this
        // total without inventing a reachable branch.
        let entry = match catalog.get(&remaining[k]) {
            Ok(entry) => entry,
            Err(_) => break,
        };
        let is_last = (k + 1) == remaining.len();
        let candidate_cursor = if is_last {
            None
        } else {
            // The compact continuation (issue #206): a small, snapshot-free
            // token, because the URI path already carries the snapshot binding
            // the full-form token used to duplicate — the raw full form made
            // the concrete URI exceed the identifier cap for long stored
            // snapshot ids. The concrete encoded URI is measured against the
            // cap before publication (the guard after the greedy loop).
            Some(
                CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), None, start + k + 1)
                    .to_token(),
            )
        };
        let mut candidate_commands = chosen.clone();
        candidate_commands.push(catalog_entry_view_from(entry));
        let candidate = CommandPageView {
            snapshot_id: snapshot_id.as_str().to_string(),
            commands: candidate_commands,
            next_cursor: candidate_cursor.clone(),
            next_page_uri: candidate_cursor
                .as_deref()
                .map(|token| command_page_uri_continuation(snapshot_id.as_str(), token)),
            truncated: !is_last,
        };
        if command_page_payload_bytes(&candidate) > budget {
            if chosen.is_empty() {
                // This walk's very first entry already exceeds the
                // single-page payload budget: no page can carry it, and an
                // empty page would repeat forever. Surface a bounded, typed
                // rejection instead — never a silent drop, never an empty
                // repeated page.
                return Err(CommandPageError::EntryTooLarge {
                    key: remaining[k].clone(),
                });
            }
            break;
        }
        chosen = candidate.commands;
        truncated = candidate.truncated;
        next_cursor = candidate.next_cursor;
        next_page_uri = candidate.next_page_uri;
        k += 1;
    }

    // 5. The publish-time guard (issue #206): measure the concrete encoded
    //    continuation URI before it is advertised. A page whose continuation
    //    would exceed the identifier cap is never published — the same server
    //    would reject the link on read — so the read surfaces a bounded,
    //    typed error instead. This is the deliberate documented boundary:
    //    snapshots accepted and stored under the id grammar stay loadable,
    //    and only the URI publication is bounded.
    if let Some(uri) = next_page_uri.as_deref()
        && uri.len() > MAX_IDENTIFIER_BYTES
    {
        return Err(CommandPageError::ContinuationUriTooLarge {
            uri_bytes: uri.len(),
            snapshot_id_bytes: snapshot_id.as_str().len(),
        });
    }

    Ok(CommandPageView {
        snapshot_id: snapshot_id.as_str().to_string(),
        commands: chosen,
        next_cursor,
        next_page_uri,
        truncated,
    })
}

// ---------------------------------------------------------------------------
// Tests: AC1 + AC2, total, pure, offline. No upstream, no process, no network.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use crate::mcp::schema::{SectionResourceView, catalog_resource};
    use crate::model::{CommandEntry, CommandKey, SectionId};
    use crate::pagination::{
        CatalogCursor, Cursor, CursorError, FilterKey, MismatchField, Operation,
    };
    use crate::registry::SourceCollection;
    use rmcp::model::ErrorCode;
    use std::str::FromStr;

    // ----- fixtures ------------------------------------------------------

    /// A complete, eight-source bundled snapshot with real sections and a
    /// command catalog — the offline seam, like the sibling `list_sources`.
    fn snapshot() -> SnapshotManifest {
        crate::bundled::manifest()
    }

    fn catalog() -> CommandCatalog {
        CommandCatalog::combined()
    }

    fn as_of() -> Instant {
        Instant::parse("2026-01-01T00:00:00Z").expect("a valid instant")
    }

    fn threshold() -> StaleThreshold {
        StaleThreshold::days(30)
    }

    // ----- the resource builders (AC1) -----------------------------------

    #[test]
    fn the_catalog_and_section_resources_advertise_json_and_stable_uris() {
        // The catalog resource and a concrete section resource are both served as
        // `application/json`. Issue #172: the section resource is now a concrete,
        // readable URI (never the obsolete unbound `rust-docs://section/{id}`
        // template), built by [`section_resource_from_uri`].
        let catalog = catalog_resource();
        let section = section_resource_from_uri(&section_uri(
            snapshot().body.snapshot_id.as_str(),
            "cargo/01-build#build",
        ));
        for r in [&catalog, &section] {
            assert_eq!(
                r.mime_type.as_deref(),
                Some("application/json"),
                "each resource is application/json"
            );
        }
        // The catalog builder delegates to the [048] schema and carries the
        // stable catalog URI.
        assert_eq!(catalog.uri, CATALOG_URI);
        assert_eq!(CATALOG_URI, "rust-docs://catalog");
        // The section resource is a concrete, snapshot-scoped URI — never an
        // unbound template (no `{id}` placeholder, always under `snapshots/`).
        assert!(
            section.uri.starts_with(SECTION_RESOURCE_PREFIX),
            "the section resource is snapshot-scoped: {}",
            section.uri
        );
        assert!(
            !section.uri.contains("{"),
            "the section resource is concrete, not a template: {}",
            section.uri
        );
    }

    #[test]
    fn the_section_resource_is_advertised_and_json() {
        let m = snapshot();
        let section = section_resource_from_uri(&section_uri(
            m.body.snapshot_id.as_str(),
            "cargo/01-build#build",
        ));
        assert_eq!(section.mime_type.as_deref(), Some("application/json"));
        // The `SectionResourceView` is the section resource's payload schema.
        let view = SectionResourceView::default();
        assert_eq!(view.section.snapshot_id, "");
    }

    // #172: a section resource advertised by discovery is one the server actually
    // reads — the descriptor's URI round-trips through the parser and resolves.
    #[test]
    fn an_advertised_section_resource_uri_round_trips_to_a_read() {
        let m = snapshot();
        // A section the snapshot actually carries.
        let section_id = "api-guidelines/about#rust-api-guidelines";
        let uri = section_uri(m.body.snapshot_id.as_str(), section_id);
        let descriptor = section_resource_from_uri(&uri);
        // The advertised URI is exactly the readable one: it parses through the
        // canonical parser and reads the section the snapshot serves.
        let (parsed_snapshot, parsed_section) =
            parse_section_resource_uri(&descriptor.uri).expect("the advertised URI is canonical");
        assert_eq!(parsed_snapshot.as_str(), m.body.snapshot_id.as_str());
        assert_eq!(parsed_section.as_str(), section_id);
    }

    // ----- AC1: concrete, URI-safe resource identities -------------------

    #[test]
    fn the_catalog_advertises_the_active_snapshot_and_command_page_uri() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");

        // The active snapshot is advertised.
        assert_eq!(view.snapshot_id, m.body.snapshot_id.as_str());
        assert!(
            view.corpus_hash.starts_with("c128-"),
            "the corpus hash is advertised"
        );

        // The concrete command-catalog page URI is advertised.
        let expected = command_page_uri(m.body.snapshot_id.as_str());
        assert_eq!(
            view.resource_uris.first().map(String::as_str),
            Some(expected.as_str()),
            "the first resource identity is the command-catalog page URI"
        );
        assert!(expected.starts_with("rust-docs://snapshots/"));
        assert!(expected.ends_with("/commands"));
    }

    #[test]
    fn advertised_section_uris_are_exact_known_identities_not_arbitrary_paths() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");

        let snap = m.body.snapshot_id.as_str();
        let catalog = catalog();
        // Every advertised section URI must (a) name a section the catalog
        // actually cites, and (b) be the exact URI the builder produces — never
        // a filesystem path or a caller-supplied string.
        let cited: Vec<String> = catalog
            .keys()
            .iter()
            .filter_map(|key| catalog.get(key).ok())
            .flat_map(|entry| {
                entry
                    .upstream_sections
                    .iter()
                    .map(|s| s.as_str().to_string())
            })
            .collect();

        for uri in &view.resource_uris {
            if let Some(after) = uri.strip_prefix("rust-docs://snapshots/") {
                assert!(
                    after.starts_with(&format!("{snap}/")),
                    "URI names the snapshot: {uri}"
                );
                // No filesystem-path characters leak into the URI.
                assert!(
                    !uri.contains('\\') && !uri.contains(":////"),
                    "the URI is URI-safe: {uri}"
                );
            }
        }
        // Every advertised section URI is one the builder produced for a section
        // the catalog cites.
        for uri in &view.resource_uris {
            if let Some(sid) = uri.strip_prefix(&format!("rust-docs://snapshots/{snap}/sections/"))
            {
                assert!(
                    cited.iter().any(|s| s == sid),
                    "advertised section URI {uri} names a section the catalog cites"
                );
            }
        }
    }

    #[test]
    fn section_uris_are_uri_safe_and_round_trip_through_the_section_id_grammar() {
        // The section ids the catalog cites are validated `SectionId`s, so the
        // advertised section URIs carry URI-safe ids that parse back through the
        // section grammar.
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");
        let prefix = format!(
            "rust-docs://snapshots/{}/sections/",
            m.body.snapshot_id.as_str()
        );
        for uri in &view.resource_uris {
            let Some(sid) = uri.strip_prefix(&prefix) else {
                continue;
            };
            let parsed = SectionId::from_str(sid).unwrap_or_else(|_| {
                panic!("advertised section id is not a valid SectionId: {sid}")
            });
            assert_eq!(parsed.as_str(), sid);
        }
    }

    #[test]
    fn catalog_resource_view_conforms_to_its_output_schema() {
        // AC1: the value this module builds agrees with the [048] schema.
        use crate::mcp::schema::{output_schema, value_conforms};
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");
        let json = serde_json::to_value(&view).expect("the view serialises");
        let schema = output_schema::<CatalogResourceView>();
        value_conforms(&schema, &json)
            .unwrap_or_else(|e| panic!("catalog view does not conform: {e}\n{json}"));
    }

    #[test]
    fn command_page_view_conforms_to_its_output_schema() {
        // #200 F-2: the value the command-page reader builds agrees with the
        // [048] schema — the focused counterpart of the catalog conformance
        // test above, so a schema drift in `CommandPageView` fails here too
        // rather than only over the wire. The served first page is the
        // representative value: truncated, both continuations present, and
        // every entry carrying its key, purpose, and source references. (The
        // terminal page's continuation-free shape is exercised by the walk
        // test over the wire.)
        use crate::mcp::schema::{output_schema, value_conforms};
        let m = snapshot();
        let served = served_catalog(&m);
        let base = command_page_uri(m.body.snapshot_id.as_str());
        let view = read_command_page(&served, &m, &base, 0).expect("the first page reads");
        let json = serde_json::to_value(&view).expect("the view serialises");
        let schema = output_schema::<CommandPageView>();
        value_conforms(&schema, &json)
            .unwrap_or_else(|e| panic!("command page view does not conform: {e}\n{json}"));
    }

    // [174] The catalog's source rows carry the same snapshot-derived scope/
    // provenance `list_sources` surfaces, and the catalog advertises the same
    // concrete command-catalog URI — the two discovery surfaces stay consistent
    // because the source view is a single delegated projection.
    #[test]
    fn catalog_sources_carry_the_same_scope_and_provenance_as_list_sources() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");

        // Every catalog source row carries a real entry URL, a non-zero section
        // count, a channel, and a recorded parser — the same fields list_sources
        // surfaces.
        assert_eq!(view.sources.len(), 8, "the catalog lists all eight sources");
        for source in &view.sources {
            assert!(
                source.entry_url.starts_with("http"),
                "catalog source {} has a real entry URL",
                source.id
            );
            assert!(
                source.section_count > 0,
                "catalog source {} contributes sections",
                source.id
            );
            assert!(
                !source.channel.is_empty(),
                "catalog source {} reports a channel",
                source.id
            );
            assert!(
                source.parser.starts_with("rust-docs-mcp/"),
                "catalog source {} records its parser",
                source.id
            );
        }

        // The catalog advertises the same concrete command-catalog URI
        // (`rust-docs://snapshots/{id}/commands`) that list_sources reports.
        let expected = format!(
            "rust-docs://snapshots/{}/commands",
            m.body.snapshot_id.as_str()
        );
        assert!(
            view.resource_uris.iter().any(|uri| uri == &expected),
            "the catalog advertises the command-catalog URI the client fetches"
        );
    }

    // ----- AC1: the catalog resource result is cap-bounded ----------------

    #[test]
    fn the_catalog_resource_result_is_structured_and_within_cap() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");
        let structured = catalog_resource_result(&view, 0).expect("the result fits the cap");
        assert!(structured.is_object(), "the result is a JSON object");
        assert_eq!(
            structured["snapshot_id"],
            serde_json::Value::String(m.body.snapshot_id.as_str().to_string()),
        );
        // The text rendering carries the snapshot identity and the resource URIs.
        let text = render_catalog(&view);
        assert!(text.contains(&format!("snapshot {}", m.body.snapshot_id.as_str())));
        assert!(text.contains("rust-docs://snapshots/"));
        // Both forms fit the cap.
        assert!(serde_json::to_vec(&structured).expect("serialise").len() <= MAX_RESPONSE_BYTES);
        assert!(text.len() <= MAX_RESPONSE_BYTES);
    }

    // ----- AC2: the command-catalog pages are bounded and explicit -------

    #[test]
    fn the_first_page_lists_keys_purposes_and_source_references() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");

        // Every returned entry carries its key, a non-empty short purpose, and
        // the upstream section ids it cites (the "source references").
        for entry in &view.commands {
            assert!(!entry.key.is_empty(), "each entry has a key");
            assert!(!entry.purpose.is_empty(), "each entry has a short purpose");
            assert!(
                !entry.upstream_sections.is_empty(),
                "each entry cites upstream sections (source references)"
            );
        }
        // The first page is a prefix of the catalog's keys, in catalog order.
        let keys = catalog().keys();
        let page_keys: Vec<String> = view.commands.iter().map(|e| e.key.clone()).collect();
        assert!(
            keys.starts_with(&page_keys),
            "the first page is a prefix of the catalog keys in order"
        );
        assert_eq!(
            view.commands.len(),
            keys.len().min(5),
            "the default limit is five"
        );
        assert!(view.truncated, "the full catalog paginates");
        assert!(
            view.next_cursor.is_some(),
            "a truncated page carries a next cursor"
        );
    }

    #[test]
    fn walking_all_pages_reproduces_the_full_catalog_in_order() {
        let m = snapshot();
        let expected = catalog().keys();

        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let view = catalog_resource_view(
                &m,
                &catalog(),
                None,
                cursor.as_deref(),
                as_of(),
                threshold(),
                0,
            )
            .expect("the page builds");
            for entry in &view.commands {
                seen.push(entry.key.clone());
            }
            pages += 1;
            if view.next_cursor.is_none() {
                break;
            }
            cursor = view.next_cursor.clone();
            // Guard against an infinite loop: a bounded number of pages.
            assert!(
                pages <= 10,
                "the catalog paginates in a bounded number of pages"
            );
        }

        assert_eq!(seen, expected, "concatenated pages equal the full catalog");
        assert!(pages >= 2, "the full catalog spans more than one page");
    }

    #[test]
    fn a_requested_limit_is_honoured_and_echoed_as_truncation() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), Some(3), None, as_of(), threshold(), 0)
            .expect("the page builds");
        assert_eq!(
            view.commands.len(),
            3,
            "a limit of three returns three keys"
        );
        assert!(
            view.truncated && view.next_cursor.is_some(),
            "a sub-full page is truncated with a continuation"
        );
    }

    #[test]
    fn a_zero_limit_yields_an_empty_page_with_a_continuation() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), Some(0), None, as_of(), threshold(), 0)
            .expect("the page builds");
        assert!(
            view.commands.is_empty(),
            "a zero-limit page returns no commands"
        );
        assert!(view.truncated, "an empty page knows more commands exist");
        assert!(
            view.next_cursor.is_some(),
            "an empty page carries a continuation to resume"
        );
        // No commands => no section URIs, but the command page URI is still
        // advertised.
        assert_eq!(
            view.resource_uris,
            vec![command_page_uri(m.body.snapshot_id.as_str())],
        );
    }

    // ----- AC2: a foreign / malformed cursor is rejected -----------------

    #[test]
    fn a_malformed_cursor_is_rejected_as_malformed() {
        let m = snapshot();
        let err = command_inventory(&catalog(), &m, None, Some("not-a-cursor"))
            .expect_err("a malformed cursor is rejected");
        assert!(
            matches!(err, CursorError::Malformed(_)),
            "garbage is malformed: {err:?}"
        );
    }

    #[test]
    fn a_foreign_operation_cursor_is_a_mismatch() {
        // A cursor minted for a different operation cannot resume the catalog
        // stream.
        use crate::pagination::{Cursor, FilterKey};
        let m = snapshot();
        let foreign = Cursor::mint(
            Operation::Search,
            &FilterKey::all(),
            None,
            &m.body.snapshot_id,
            0,
        )
        .to_token();
        let err = command_inventory(&catalog(), &m, None, Some(&foreign))
            .expect_err("a foreign-operation cursor is rejected");
        match err {
            CursorError::Mismatch {
                field: MismatchField::Operation,
                ..
            } => {}
            other => panic!("expected an operation mismatch, got {other:?}"),
        }
    }

    #[test]
    fn a_foreign_snapshot_cursor_is_a_mismatch() {
        use crate::pagination::{Cursor, FilterKey};
        let m = snapshot();
        let other = crate::model::SnapshotId::new("fixture-other-snapshot")
            .expect("a URI-safe snapshot id");
        let foreign =
            Cursor::mint(Operation::Catalog, &FilterKey::all(), None, &other, 0).to_token();
        let err = command_inventory(&catalog(), &m, None, Some(&foreign))
            .expect_err("a foreign-snapshot cursor is rejected");
        match err {
            CursorError::Mismatch {
                field: MismatchField::Snapshot,
                ..
            } => {}
            other => panic!("expected a snapshot mismatch, got {other:?}"),
        }
    }

    #[test]
    fn the_catalog_view_rejects_a_malformed_cursor() {
        let m = snapshot();
        let err = catalog_resource_view(
            &m,
            &catalog(),
            None,
            Some("garbage"),
            as_of(),
            threshold(),
            0,
        )
        .expect_err("a malformed cursor rejects the view build");
        // Mapped to an operational error at this layer; the [048] contract maps
        // it to INVALID_PARAMS for the client.
        assert!(
            err.to_string().contains("cursor"),
            "the rejection names the cursor: {err}"
        );
    }

    #[test]
    fn a_matching_catalog_cursor_resumes_the_next_page() {
        // Page 1 mints a cursor; resuming it returns the following keys.
        let m = snapshot();
        let page1 = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("page 1 builds");
        let cursor = page1.next_cursor.clone().expect("page 1 is truncated");
        let page2 =
            catalog_resource_view(&m, &catalog(), None, Some(&cursor), as_of(), threshold(), 0)
                .expect("page 2 resumes");
        // The two pages are disjoint and together a prefix of the catalog.
        let keys: Vec<String> = catalog().keys();
        let p1: Vec<String> = page1.commands.iter().map(|e| e.key.clone()).collect();
        let p2: Vec<String> = page2.commands.iter().map(|e| e.key.clone()).collect();
        let p1_set: std::collections::BTreeSet<String> = p1.iter().cloned().collect();
        assert!(
            p2.iter().all(|k| !p1_set.contains(k)),
            "consecutive pages are disjoint"
        );
        let mut expected = p1;
        expected.extend(p2);
        assert!(
            keys.starts_with(&expected),
            "page1 ++ page2 is a prefix of the catalog"
        );
    }

    // ----- issue #201: the frame-bounded root page -----------------------

    /// A synthetic catalog of `n` entries sharing one purpose — the fixture for
    /// the frame-budget root page (issue #201). Keys are `cmd-0`..`cmd-{n-1}`,
    /// in catalog order; [`CommandCatalog::from_entries`] is a passthrough, so
    /// the purposes are served verbatim.
    fn wide_catalog(n: usize, purpose: &str) -> CommandCatalog {
        let entries: Vec<CommandEntry> = (0..n)
            .map(|i| synthetic_entry(&format!("cmd-{i}"), purpose))
            .collect();
        CommandCatalog::from_entries(entries)
    }

    /// The report-derived metadata pieces [`root_catalog_view`] needs, for a
    /// test that builds a candidate page directly.
    fn root_metadata(m: &SnapshotManifest) -> (SnapshotId, String, Vec<SourceStatusView>) {
        let report = build_report(m, as_of(), threshold());
        let corpus_hash = corpus_hash(m).expect("the corpus hashes");
        let sources: Vec<SourceStatusView> = report.sources.iter().map(source_view_from).collect();
        (report.snapshot_id, corpus_hash, sources)
    }

    #[test]
    fn wide_entries_shrink_the_root_page_and_the_continuation_walks_losslessly() {
        // Eight plain-wide entries: the default five-key inventory page
        // overflows the frame budget once the escaped payload is measured
        // (issue #201), so the root page trims to the largest prefix that
        // fits instead of emitting an oversized frame or rejecting outright.
        let m = snapshot();
        let catalog = wide_catalog(8, &"x".repeat(6_500));
        let view = catalog_resource_view(&m, &catalog, None, None, as_of(), threshold(), 0)
            .expect("a wide catalog still serves a bounded root page");

        // The emitted page fits the budget on its escaped payload, and the
        // trim is observable: fewer entries than the five-key inventory page.
        assert!(
            catalog_payload_bytes(&view) <= catalog_payload_budget(0),
            "the emitted root page fits the frame budget"
        );
        assert!(
            view.commands.len() < 5,
            "the wide entries trim the root page below the inventory page"
        );
        // The shortened page keeps the full source metadata and a working
        // resource link, so discovery stays usable.
        assert_eq!(view.sources.len(), 8, "the trimmed page keeps all sources");
        assert_eq!(
            view.resource_uris.first().map(String::as_str),
            Some(command_page_uri(m.body.snapshot_id.as_str()).as_str()),
            "the trimmed page keeps the command-catalog page URI"
        );
        assert!(
            view.truncated && view.next_cursor.is_some(),
            "the trimmed page carries a continuation"
        );

        // Following only the returned continuation URIs reproduces the full
        // ordered inventory with no skips, duplicates, or repeats.
        let mut seen: Vec<String> = view.commands.iter().map(|e| e.key.clone()).collect();
        let mut uri = view.next_page_uri.clone().expect("a continuation URI");
        let mut pages = 1;
        loop {
            let page = read_command_page(&catalog, &m, &uri, 0).expect("the continuation reads");
            seen.extend(page.commands.iter().map(|e| e.key.clone()));
            pages += 1;
            assert!(pages <= 10, "the walk is bounded");
            match page.next_page_uri {
                Some(next) => uri = next,
                None => break,
            }
        }
        assert_eq!(seen, catalog.keys(), "the walk reproduces the full catalog");
    }

    #[test]
    fn a_quote_dense_page_is_measured_on_its_escaped_payload_not_the_raw_one() {
        // The old bug shape (issue #201): a page whose *unescaped*
        // serialisation fits under the cap, but whose escaped wire payload —
        // the bytes `contents[].text` actually carries — does not.
        // Quote/backslash-heavy purposes sit in that window, so the old
        // unescaped measurement let an oversized frame through.
        let purpose: String = (0..3_700)
            .map(|i| match i % 10 {
                0..=2 => '"', // 30% quotes
                3 => '\\',    // 10% backslashes
                _ => 'x',     // 60% plain
            })
            .collect();
        let m = snapshot();
        let catalog = wide_catalog(5, &purpose);

        // Precondition: the full five-entry page sits in the bug window — its
        // unescaped body fits the cap, its escaped wire payload does not.
        let (snapshot_id, corpus_hash, sources) = root_metadata(&m);
        let all: Vec<CommandEntryView> = catalog
            .keys()
            .iter()
            .map(|k| catalog_entry_view_from(catalog.get(k).expect("a catalog key resolves")))
            .collect();
        let full = root_catalog_view(&snapshot_id, &corpus_hash, &sources, &all, 0, all.len());
        let unescaped = serde_json::to_string(&full).expect("serialise").len();
        assert!(
            unescaped <= MAX_RESPONSE_BYTES,
            "precondition: the unescaped full page fits the cap ({unescaped})"
        );
        let escaped = catalog_payload_bytes(&full);
        assert!(
            escaped > MAX_RESPONSE_BYTES,
            "precondition: the escaped full page overflows the cap ({escaped})"
        );

        // The fix: the emitted root page is measured on the escaped payload
        // and trimmed to fit — never an oversized frame, never a discovery
        // dead end while the metadata fits.
        let view = catalog_resource_view(&m, &catalog, None, None, as_of(), threshold(), 0)
            .expect("the escaped boundary trims instead of rejecting");
        assert!(
            catalog_payload_bytes(&view) <= catalog_payload_budget(0),
            "the emitted page fits the frame budget"
        );
        assert!(
            view.commands.len() < 5,
            "the quote-dense entries trim the root page"
        );
        assert!(view.truncated, "the trimmed page knows keys follow");
    }

    #[test]
    fn an_unpageable_entry_yields_a_metadata_only_root_page_and_a_bounded_dedicated_read() {
        // A single command whose purpose alone overflows every page budget:
        // issue #201's unpageable case. The root page is a bounded *success*
        // carrying the snapshot metadata and the first dedicated command-page
        // URI; the dedicated surface then gives the explicit bounded
        // rejection — never an oversized frame, never a silent stall.
        let m = snapshot();
        let catalog = wide_catalog(1, &"x".repeat(40_000));
        let view = catalog_resource_view(&m, &catalog, None, None, as_of(), threshold(), 0)
            .expect("the metadata-only root page is a bounded success");

        assert!(
            view.commands.is_empty(),
            "no entry fits: the root page carries none"
        );
        assert_eq!(view.snapshot_id, m.body.snapshot_id.as_str());
        assert!(!view.corpus_hash.is_empty(), "the corpus hash is kept");
        assert_eq!(view.sources.len(), 8, "the source metadata is kept");
        assert_eq!(
            view.resource_uris,
            vec![command_page_uri(m.body.snapshot_id.as_str())],
            "the command-catalog page URI is advertised"
        );
        assert!(
            view.truncated && view.next_cursor.is_some(),
            "the stream knows an entry follows"
        );

        // Following the advertised continuation, the dedicated surface gives
        // the explicit bounded rejection for the unpageable entry.
        let uri = view.next_page_uri.clone().expect("a continuation URI");
        let err = read_command_page(&catalog, &m, &uri, 0)
            .expect_err("the entry is unpageable on the dedicated surface");
        match err {
            CommandPageError::EntryTooLarge { key } => {
                assert_eq!(key, "cmd-0", "the rejection names the unpageable entry")
            }
            other => panic!("expected EntryTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn the_root_page_cites_only_the_emitted_entries_sections_deduplicated() {
        // Two entries; the first is wide enough that the frame budget emits
        // only it (issue #201), so the second entry's sections must not
        // appear, and the first entry's repeated citation is deduplicated in
        // order.
        let m = snapshot();
        let shared = SectionId::from_str("cargo/01-build#build").expect("a valid section");
        let first_only = SectionId::from_str("cargo/02-test#test").expect("a valid section");
        let second_only = SectionId::from_str("rustc/01-intro#intro").expect("a valid section");
        let entries = vec![
            CommandEntry {
                key: CommandKey::new("cmd-0").expect("a valid key"),
                purpose: "x".repeat(20_000),
                upstream_sections: vec![shared.clone(), first_only.clone(), shared.clone()],
                syntax: vec![],
                examples: vec![],
                prerequisites: vec![],
                compatibility: vec![],
                effect_notes: vec![],
            },
            CommandEntry {
                key: CommandKey::new("cmd-1").expect("a valid key"),
                purpose: "x".repeat(14_000),
                upstream_sections: vec![second_only.clone()],
                syntax: vec![],
                examples: vec![],
                prerequisites: vec![],
                compatibility: vec![],
                effect_notes: vec![],
            },
        ];
        let catalog = CommandCatalog::from_entries(entries);
        let view = catalog_resource_view(&m, &catalog, None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");

        // Only the first entry fits: the emitted page is the frame-bounded
        // prefix, and the continuation points at the second entry.
        assert_eq!(
            view.commands.len(),
            1,
            "only the first entry fits the budget"
        );
        let sid = m.body.snapshot_id.as_str();
        assert_eq!(
            view.resource_uris,
            vec![
                command_page_uri(sid),
                section_uri(sid, "cargo/01-build#build"),
                section_uri(sid, "cargo/02-test#test"),
            ],
            "the emitted entry's sections are cited once, in order"
        );
        assert!(
            !view
                .resource_uris
                .contains(&section_uri(sid, "rustc/01-intro#intro")),
            "the unemitted entry's sections are not cited"
        );
        assert!(
            view.truncated,
            "the second entry follows via the continuation"
        );
    }

    // ----- AC1/AC2: the per-source status rows are advertised ------------

    #[test]
    fn the_catalog_advertises_all_sources_in_registry_order() {
        let m = snapshot();
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");
        assert_eq!(view.sources.len(), 8, "all eight sources are advertised");
        let order: Vec<&str> = view.sources.iter().map(|s| s.id.as_str()).collect();
        let expected: Vec<&str> = SourceCollection::ALL.iter().map(|s| s.id()).collect();
        assert_eq!(order, expected, "the sources are in registry order");
    }

    // ----- determinism + leak-free --------------------------------------

    #[test]
    fn the_catalog_view_is_deterministic() {
        let m = snapshot();
        let a = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("builds");
        let b = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("builds");
        assert_eq!(a, b, "two builds of the same inputs are identical");
    }

    #[test]
    fn catalog_resource_result_rejects_an_over_cap_view() {
        // A view whose serialised body alone exceeds the cap is rejected
        // defensively.
        let wide = "x".repeat(4096);
        let mut view =
            catalog_resource_view(&snapshot(), &catalog(), None, None, as_of(), threshold(), 0)
                .expect("the base catalog builds");
        view.commands = (0..128)
            .map(|i| CommandEntryView {
                key: format!("cmd-{i}"),
                purpose: wide.clone(),
                upstream_sections: vec![],
                syntax: vec![],
                examples: vec![],
                prerequisites: vec![],
                compatibility: vec![],
                effect_notes: vec![],
            })
            .collect();
        view.resource_uris = vec![format!("rust-docs://snapshots/s/sections/{wide}")];
        // Precondition: the serialised body really exceeds the cap.
        assert!(
            serde_json::to_vec(&view).expect("serialise").len() > MAX_RESPONSE_BYTES,
            "precondition: the view exceeds the cap"
        );
        let err = catalog_resource_result(&view, 0).expect_err("an over-cap view is rejected");
        assert!(
            err.to_string().contains("exceeds the")
                && err.to_string().contains(&MAX_RESPONSE_BYTES.to_string()),
            "the rejection names the cap: {err}"
        );
    }

    #[test]
    fn the_module_touches_no_process_filesystem_or_network() {
        // The module is documentation-only: no process-execution, filesystem, or
        // network primitive may appear in its source. The forbidden tokens are
        // assembled from pieces so this test's own source never matches its own
        // scan.
        let source = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/mcp/resources.rs"));
        let forbidden = [
            "std::".to_string() + "process",
            "std::".to_string() + "fs",
            "std::".to_string() + "net",
            "Command::".to_string() + "new",
            ".spaw".to_string() + "n(",
            "req".to_string() + "west",
        ];
        for needle in &forbidden {
            assert!(
                !source.contains(needle.as_str()),
                "resources must contain no process/fs/network primitive, but found: {needle}"
            );
        }
    }

    #[test]
    fn an_unmapped_cursor_error_maps_to_invalid_params_through_the_contract() {
        // The [048] `ProtocolError` contract maps a cursor error to
        // INVALID_PARAMS; confirm the mapping the handler relies on.
        use crate::mcp::protocol_error::ProtocolError;
        use rmcp::model::ProtocolVersion;
        let pre = CursorError::Malformed("x".to_string())
            .protocol_error(Some(&ProtocolVersion::V_2025_11_25));
        assert_eq!(pre.code, ErrorCode::INVALID_PARAMS);
    }

    // ===== [055] AC1: a section-resource read == the get_section tool read =====

    #[test]
    fn a_resource_read_and_the_tool_read_return_identical_content_and_provenance() {
        // AC1: the section resource serves the exact `SectionView` `get_section`
        // serves for the same section — both compose the shared
        // `get_section::view_from` projection, so content and provenance cannot
        // drift. A small section is used so the tool's body clip is a no-op and
        // the two reads are byte-identical.
        let m = snapshot();
        let id = "cargo/commands%2Fcargo-build#cargo-build1";
        let uri = section_uri(m.body.snapshot_id.as_str(), id);

        let tool = crate::mcp::get_section::get_section(
            &m,
            &crate::mcp::schema::GetSectionRequest {
                section_id: id.to_string(),
                cursor: None,
            },
            as_of(),
            threshold(),
        )
        .expect("the tool read resolves");

        let resource = read_section_resource(&m, &uri, as_of(), threshold())
            .expect("the resource read resolves");

        assert_eq!(
            tool.section, resource,
            "AC1: the resource read and the tool read agree on content + provenance"
        );
        // Provenance in particular is identical: snapshot identity, source, and
        // the verbatim body.
        assert_eq!(resource.snapshot_id, m.body.snapshot_id.as_str());
        assert_eq!(resource.source, "cargo");
        assert!(!resource.body.is_empty(), "the body is served verbatim");
    }

    #[test]
    fn a_section_resource_read_serves_the_section_provenance() {
        // The resource read carries the section's full provenance: id, source,
        // canonical URL, snapshot identity, and a freshness verdict the read
        // computed (never invented).
        let m = snapshot();
        let uri = section_uri(
            m.body.snapshot_id.as_str(),
            "cargo/commands%2Fcargo-build#cargo-build1",
        );
        let view = read_section_resource(&m, &uri, as_of(), threshold())
            .expect("the resource read resolves");
        assert_eq!(view.id, "cargo/commands%2Fcargo-build#cargo-build1");
        assert_eq!(view.source, "cargo");
        assert_eq!(view.snapshot_id, m.body.snapshot_id.as_str());
        assert!(
            matches!(view.freshness.as_str(), "fresh" | "stale" | "unknown"),
            "a freshness verdict is reported: {}",
            view.freshness
        );
        assert!(!view.body.is_empty(), "the body is served");
    }

    #[test]
    fn a_uri_naming_another_snapshot_is_a_mismatch_not_a_read() {
        // AC2: a section resource is named under the active snapshot; a URI
        // naming another snapshot is rejected before any read.
        let m = snapshot();
        let other = crate::model::SnapshotId::new("fixture-other-snapshot").expect("a URI-safe id");
        let uri = section_uri(other.as_str(), "cargo/commands%2Fcargo-build");
        let err = read_section_resource(&m, &uri, as_of(), threshold())
            .expect_err("a foreign-snapshot URI is rejected");
        assert!(
            matches!(err, SectionResourceError::MismatchedSnapshot { .. }),
            "a foreign-snapshot URI is a MismatchedSnapshot, got {err:?}"
        );
    }

    #[test]
    fn a_valid_but_absent_section_is_unknown_not_a_fabricated_read() {
        // AC2: a section id that parses through the grammar but is absent from the
        // active snapshot is a typed not-found, never a fabricated section.
        let m = snapshot();
        let uri = section_uri(
            m.body.snapshot_id.as_str(),
            "cargo/commands%2Fdoes-not-exist",
        );
        let err = read_section_resource(&m, &uri, as_of(), threshold())
            .expect_err("an absent section fails");
        assert!(
            matches!(err, SectionResourceError::UnknownSection { .. }),
            "an absent section is UnknownSection, got {err:?}"
        );
    }

    #[test]
    fn the_section_resource_result_is_structured_and_within_cap() {
        // The resource result carries the section under a `section` key and fits
        // the response cap.
        let m = snapshot();
        let uri = section_uri(
            m.body.snapshot_id.as_str(),
            "cargo/commands%2Fcargo-build#cargo-build1",
        );
        let view = read_section_resource(&m, &uri, as_of(), threshold())
            .expect("the resource read resolves");
        let call = section_resource_result(&view).expect("the result fits the cap");
        assert!(!call.content.is_empty(), "a text block is rendered");
        let structured = call
            .structured_content
            .as_ref()
            .expect("structured content");
        assert!(
            structured.get("section").is_some(),
            "the payload carries the section"
        );
        assert_eq!(
            structured["section"]["id"],
            "cargo/commands%2Fcargo-build#cargo-build1"
        );
    }

    // ===== [055] AC2: the URI grammar rejects non-canonical forms ===========

    #[test]
    fn the_parser_accepts_a_canonical_section_uri_and_round_trips() {
        // A canonical `rust-docs://snapshots/{snap}/sections/{id}` URI parses to
        // its snapshot + section components.
        let m = snapshot();
        let uri = section_uri(m.body.snapshot_id.as_str(), "cargo/commands%2Fcargo-build");
        let (snap, section) = parse_section_resource_uri(&uri).expect("a canonical URI parses");
        assert_eq!(snap, m.body.snapshot_id);
        assert_eq!(section.as_str(), "cargo/commands%2Fcargo-build");
    }

    #[test]
    fn a_non_canonical_uri_is_malformed_without_filesystem_access() {
        // AC2: a bare, prefix-less, or filesystem-style URI is rejected by the
        // grammar — never read from a path.
        let m = snapshot();
        let commands_segment = format!(
            "rust-docs://snapshots/{}/commands",
            m.body.snapshot_id.as_str()
        );
        for bad in [
            "rust-docs://section/cargo/commands%2Fcargo-build", // the old bare form
            "cargo/commands%2Fcargo-build",                     // no prefix
            "/etc/passwd",                                      // a filesystem path
            "not-a-uri",
            commands_segment.as_str(), // a non-`sections` segment
        ] {
            let err = parse_section_resource_uri(bad).expect_err("rejected");
            assert!(
                matches!(err, SectionResourceError::MalformedUri { .. }),
                "{bad} must be MalformedUri, got {err:?}"
            );
        }
    }

    #[test]
    fn a_path_traversal_section_uri_is_rejected_without_filesystem_access() {
        // AC2: a raw `/` after the source separator fails the section-id grammar,
        // so a traversal never reaches a filesystem read.
        let m = snapshot();
        let snap = m.body.snapshot_id.as_str();
        for bad in [
            format!("rust-docs://snapshots/{snap}/sections/../../etc/passwd"),
            format!("rust-docs://snapshots/{snap}/sections/cargo/commands%2Fbuild/extra"),
        ] {
            let err = parse_section_resource_uri(&bad).expect_err("rejected");
            assert!(
                matches!(err, SectionResourceError::MalformedUri { .. }),
                "{bad} must be rejected as MalformedUri, got {err:?}"
            );
        }
    }

    // ===== [055] AC2: the section-resource discovery paginates =============

    #[test]
    fn section_resource_discovery_paginates_and_walks_every_section_uri() {
        // AC2: walking every page reproduces the snapshot's full section list in
        // deterministic order, with an explicit continuation between pages and a
        // cap-bounded envelope on each page.
        let m = snapshot();
        let mut expected: Vec<String> = m
            .body
            .sections
            .iter()
            .map(|s| section_uri(m.body.snapshot_id.as_str(), s.id.as_str()))
            .collect();
        expected.sort();

        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            let page =
                section_resource_inventory(&m, None, cursor.as_deref()).expect("the page builds");
            assert!(
                page.serialized_bytes() <= MAX_RESPONSE_BYTES,
                "every page fits the response cap"
            );
            assert_eq!(
                page.returned,
                page.uris.len(),
                "`returned` matches the page's URI count"
            );
            seen.extend(page.uris.iter().cloned());
            pages += 1;
            assert!(
                pages <= 200,
                "the discovery paginates in a bounded number of pages"
            );
            if page.truncated {
                cursor = page.next_cursor.clone();
                assert!(cursor.is_some(), "a truncated page carries a continuation");
            } else {
                assert!(
                    page.next_cursor.is_none(),
                    "the final page carries no continuation"
                );
                break;
            }
        }
        assert_eq!(
            seen, expected,
            "the walked pages equal the full section list in order"
        );
        assert!(
            !seen.is_empty(),
            "the discovery returns the snapshot's sections"
        );
    }

    #[test]
    fn a_zero_limit_section_discovery_yields_an_empty_page_with_a_continuation() {
        // A zero-limit request returns an empty page that still knows more
        // sections exist and carries a continuation to resume.
        let m = snapshot();
        let page = section_resource_inventory(&m, Some(0), None).expect("the page builds");
        assert!(page.uris.is_empty(), "a zero-limit page returns no URIs");
        assert!(
            page.truncated && page.next_cursor.is_some(),
            "an empty page knows more sections exist and resumes"
        );
    }

    #[test]
    fn a_foreign_cursor_is_rejected_for_section_discovery() {
        // A cursor minted for a different filter (the command-catalog `all`
        // filter) cannot resume the `sections` stream.
        use crate::pagination::{Cursor, FilterKey};
        let m = snapshot();
        let foreign = Cursor::mint(
            Operation::Catalog,
            &FilterKey::all(),
            None,
            &m.body.snapshot_id,
            0,
        )
        .to_token();
        let err = section_resource_inventory(&m, None, Some(foreign.as_str()))
            .expect_err("a foreign-filter cursor is rejected");
        assert!(
            matches!(err, CursorError::Mismatch { .. }),
            "a foreign-filter cursor is a Mismatch, got {err:?}"
        );
    }

    #[test]
    fn a_malformed_cursor_is_rejected_for_section_discovery() {
        let m = snapshot();
        let err = section_resource_inventory(&m, None, Some("not-a-cursor"))
            .expect_err("a malformed cursor is rejected");
        assert!(
            matches!(err, CursorError::Malformed(_)),
            "garbage is Malformed, got {err:?}"
        );
    }

    // ===== issue #199: the command-catalog page resource =================
    //
    // The catalog resource advertises a concrete, readable command-catalog
    // page URI (and, when truncated, the concrete `?cursor=` continuation);
    // these tests drive that exact read: the URI grammar, the routing, the
    // byte-bounded page walk, and the typed rejections.

    /// The catalog the server actually serves: the manifest's own published
    /// entries (issue #149's "one resolvable snapshot catalog"). Unlike the
    /// compact [`combined`] fixture, these entries carry the full upstream
    /// excerpts, so their pages are large enough to split on bytes.
    fn served_catalog(m: &SnapshotManifest) -> CommandCatalog {
        CommandCatalog::from_entries(m.body.commands.clone())
    }

    /// A synthetic entry with the given key and purpose — the fixture for the
    /// unpageable-entry rejection and the small, non-truncated catalog.
    fn synthetic_entry(key: &str, purpose: &str) -> CommandEntry {
        CommandEntry {
            key: CommandKey::new(key).expect("a valid command key"),
            purpose: purpose.to_string(),
            upstream_sections: vec![],
            syntax: vec![],
            examples: vec![],
            prerequisites: vec![],
            compatibility: vec![],
            effect_notes: vec![],
        }
    }

    #[test]
    fn the_percent_helpers_round_trip_a_cursor_token() {
        // The cursor token's JSON punctuation (`{`, `}`, `"`, `:`, `,`) is
        // percent-encoded into the URI query and decodes back byte-identically.
        let token = r#"{"kind":"rmcp-cursor","version":1,"op":"catalog"}"#;
        let encoded = percent_encode(token);
        assert!(encoded.contains("%7B"), "the opening brace is encoded");
        assert!(
            !encoded.contains('{') && !encoded.contains('"'),
            "no raw structural character survives encoding"
        );
        assert_eq!(percent_decode(&encoded).as_deref(), Some(token));
        // Multi-byte UTF-8 survives the byte-level round trip.
        let multibyte = "café — ünïcode";
        assert_eq!(
            percent_decode(&percent_encode(multibyte)).as_deref(),
            Some(multibyte)
        );
        // Strict about invalid escapes and non-UTF-8 decode results.
        assert!(
            percent_decode("%zz").is_none(),
            "a non-hex escape is rejected"
        );
        assert!(
            percent_decode("%2").is_none(),
            "a truncated escape is rejected"
        );
        assert!(percent_decode("%").is_none(), "a bare percent is rejected");
        assert!(
            percent_decode("%FF").is_none(),
            "a non-UTF-8 byte pair is rejected, never a panic"
        );
    }

    #[test]
    fn the_command_page_continuation_uri_round_trips_through_the_parser() {
        let m = snapshot();
        let token = Cursor::mint(
            Operation::Catalog,
            &FilterKey::all(),
            None,
            &m.body.snapshot_id,
            5,
        )
        .to_token();
        let uri = command_page_uri_continuation(m.body.snapshot_id.as_str(), &token);
        let parsed = parse_command_page_uri(&uri).expect("the continuation URI is canonical");
        assert_eq!(parsed.snapshot_id, m.body.snapshot_id);
        assert_eq!(
            parsed.cursor_token.as_deref(),
            Some(token.as_str()),
            "the percent-encoded token decodes back to the minted token"
        );
        // The base form parses without a cursor.
        let base = parse_command_page_uri(&command_page_uri(m.body.snapshot_id.as_str()))
            .expect("the base URI is canonical");
        assert_eq!(base.snapshot_id, m.body.snapshot_id);
        assert_eq!(base.cursor_token, None);
    }

    #[test]
    fn is_command_page_uri_routes_the_exact_page_forms() {
        let m = snapshot();
        let base = command_page_uri(m.body.snapshot_id.as_str());
        // The three canonical forms route to the command-page reader.
        assert!(is_command_page_uri(&base), "the base form routes");
        assert!(
            is_command_page_uri(&format!("{base}?cursor=abc")),
            "the continuation form routes"
        );
        assert!(
            is_command_page_uri(&format!("{base}#frag")),
            "a fragment still routes so the parser rejects it precisely"
        );
        // Everything else does not.
        assert!(
            !is_command_page_uri(CATALOG_URI),
            "the catalog resource does not route"
        );
        assert!(
            !is_command_page_uri(&format!(
                "rust-docs://snapshots/{}/sections/cargo",
                m.body.snapshot_id
            )),
            "a section resource does not route"
        );
        assert!(
            !is_command_page_uri(&format!(
                "rust-docs://snapshots/{}/command",
                m.body.snapshot_id
            )),
            "a near-miss segment does not route"
        );
        assert!(
            !is_command_page_uri("rust-docs://snapshots"),
            "the bare prefix does not route"
        );
        assert!(
            !is_command_page_uri(&format!("rust-docs://snapshots/{}", m.body.snapshot_id)),
            "a snapshot without a segment does not route"
        );
    }

    #[test]
    fn the_command_page_parser_rejects_malformed_uris() {
        // The exact-grammar rejection table: every malformed form is a typed
        // `MalformedUri`, never a panic and never a silent reinterpretation.
        let m = snapshot();
        let sid = m.body.snapshot_id.as_str();
        let base = command_page_uri(sid);
        let malformed = [
            format!("{base}#frag"),                            // a fragment anywhere
            format!("{base}?cursor=abc?def"),                  // a second `?`
            format!("{base}/extra"),                           // an extra path segment
            format!("{base}?cursor"),                          // a missing `=`
            format!("{base}?cursor=abc&cursor=def"),           // a duplicate `cursor` key
            format!("{base}?cursor=abc&other=1"),              // an extra `&` pair
            format!("{base}?foo=abc"),                         // an unknown key
            format!("{base}?cursor="),                         // an empty value
            format!("{base}?cursor=%zz"),                      // a non-hex escape
            format!("{base}?cursor=%2"),                       // a truncated escape
            format!("{base}?cursor=%FF"),                      // a non-UTF-8 decode
            format!("{base}?"),                                // a bare `?`
            format!("rust-docs://snapshots/{sid}/sections/x"), // a sections segment
            format!("rust-docs://snapshots/{sid}/command"),    // a near-miss segment
            format!("rust-docs://snapshots/{sid}"),            // no segment at all
            "rust-docs://snapshots//commands".to_string(),     // an empty snapshot id
            "rust-docs://snapshots/!!!/commands".to_string(),  // a bad snapshot grammar
            "https://example.com/commands".to_string(),        // a wrong prefix
        ];
        for uri in &malformed {
            let err = match parse_command_page_uri(uri) {
                Ok(_) => panic!("'{uri}' must be rejected, but it parsed"),
                Err(err) => err,
            };
            assert!(
                matches!(err, CommandPageError::MalformedUri { .. }),
                "'{uri}' is MalformedUri, got {err:?}"
            );
        }
        // A grammatically valid foreign snapshot is *not* a parse failure —
        // it is the read-level snapshot mismatch (covered below).
        let foreign = parse_command_page_uri("rust-docs://snapshots/other-snapshot/commands")
            .expect("a foreign snapshot is grammatically valid");
        assert_eq!(foreign.snapshot_id.as_str(), "other-snapshot");
    }

    #[test]
    fn the_command_page_parser_rejects_characters_that_would_expand_under_escaping() {
        // #200 F-1: the charset gate. Every character the gate rejects — the
        // Cc control set and the two characters JSON escaping expands —
        // is a typed `MalformedUri`, whether it rides in the cursor value
        // (the review's attack shape), the snapshot id, or the base segment.
        // A crafted URI carrying them used to parse and be echoed, and each
        // expands to up to six bytes under JSON escaping, which made the
        // envelope arithmetic's "echoed-URI escaping is a no-op" claim
        // unsound in principle.
        let m = snapshot();
        let sid = m.body.snapshot_id.as_str();
        let base = command_page_uri(sid);
        let mut malformed: Vec<String> = Vec::new();
        for c in [
            '\t', '\n', '\r', '\0', '\u{1}', '\u{7f}', '\u{9f}', '"', '\\',
        ] {
            // In the cursor value, in the snapshot id, and in the base
            // segment — every position the gate covers.
            malformed.push(format!("{base}?cursor=abc{c}def"));
            malformed.push(format!("rust-docs://snapshots/{sid}{c}/commands"));
            malformed.push(format!("rust-docs://snapshots/{sid}/command{c}s"));
        }
        for uri in &malformed {
            let err = match parse_command_page_uri(uri) {
                Ok(_) => panic!("'{uri:?}' must be rejected by the charset gate"),
                Err(err) => err,
            };
            assert!(
                matches!(err, CommandPageError::MalformedUri { .. }),
                "'{uri:?}' is MalformedUri, got {err:?}"
            );
        }
        // The gate rejects only those characters: a canonical URI — and one
        // carrying raw unreserved characters, escaping-neutral and therefore
        // cap-safe — still parses. A raw space in the cursor value is also
        // escaping-neutral, but the #206 raw-value gate rejects it there (it
        // is not a valid encoded component), so it no longer appears in this
        // list; the value-gate test below covers it.
        let still_parses = [
            base.clone(),
            format!("{base}?cursor=abc"),
            format!("{base}?cursor=a-b_c.d~e"),
        ];
        for uri in &still_parses {
            assert!(
                parse_command_page_uri(uri).is_ok(),
                "'{uri}' must still parse"
            );
        }
    }

    #[test]
    fn the_command_page_value_gate_rejects_raw_invalid_query_characters() {
        // #206: the raw-value gate runs on the raw query component *before*
        // percent-decoding. Every byte of the value must be RFC 3986
        // unreserved or a complete `%XX` escape; a raw character outside the
        // unreserved set — a raw space, tab, `+`, `*` — is a typed
        // `MalformedUri`, so the server never accepts (and never echoes) a
        // continuation link its own grammar would not reproduce. The
        // incomplete-escape and non-hex cases (`%2`, `%zz`) land here too —
        // the same `MalformedUri` outcome the malformed table already pinned,
        // now reached through the gate rather than the decode path.
        let m = snapshot();
        let sid = m.body.snapshot_id.as_str();
        let base = command_page_uri(sid);
        let rejected = [
            format!("{base}?cursor=abc def"),  // a raw ASCII space
            format!("{base}?cursor=abc\tdef"), // a raw tab
            format!("{base}?cursor=abc+def"),  // a raw `+`
            format!("{base}?cursor=abc*def"),  // a raw `*`
            format!("{base}?cursor=abc%7"),    // a truncated escape
            format!("{base}?cursor=%zz"),      // a non-hex escape
        ];
        for uri in &rejected {
            let err = match parse_command_page_uri(uri) {
                Ok(_) => panic!("'{uri}' must be rejected by the value gate"),
                Err(err) => err,
            };
            assert!(
                matches!(err, CommandPageError::MalformedUri { .. }),
                "'{uri}' is MalformedUri, got {err:?}"
            );
        }
        // The gate accepts exactly the encoded-component grammar: raw
        // unreserved characters, and `%XX` escapes in either hex case (the
        // same leniency `percent_decode`'s `to_digit(16)` has always had). A
        // server-issued continuation is fully percent-encoded and always
        // passes the gate.
        let accepted = [
            format!("{base}?cursor=a-b_c.d~e"),
            format!("{base}?cursor=%2f"),
            format!("{base}?cursor=%2F"),
            format!("{base}?cursor=%7B%22kind%22%3A%22rmcp-cursor%22%7D"),
        ];
        for uri in &accepted {
            assert!(
                parse_command_page_uri(uri).is_ok(),
                "'{uri}' must pass the value gate"
            );
        }
    }

    // ===== issue #206: the continuation URI cap ===========================
    //
    // A stored snapshot's id is unbounded by the id grammar, so a long id
    // used to push the full-form continuation URI past the identifier cap:
    // the server advertised a link it rejected on read. The compact
    // continuation plus the publish-time guard close that gap — these tests
    // pin both the readable walk and the deliberate bounded boundary.

    /// A snapshot manifest identical to the bundled one except its top-level
    /// `snapshot_id` — the long-ID fixture (issue #206). Derived by
    /// substituting only the id in the committed JSON, so the catalog,
    /// sections, and everything else stay byte-identical; the id is valid
    /// under the grammar, reproducing a previously stored long-id snapshot.
    fn snapshot_with_id(id: &str) -> SnapshotManifest {
        let mut value: Value =
            serde_json::from_str(crate::bundled::JSON).expect("the bundled JSON parses");
        value["snapshot_id"] = Value::String(id.to_string());
        let json = serde_json::to_string(&value).expect("the substituted JSON serialises");
        SnapshotManifest::from_json_str(&json).expect("the long-id manifest validates")
    }

    #[test]
    fn a_long_snapshot_id_keeps_advertised_continuations_readable() {
        // Issue #206 AC1 at the unit seam: a 2,007-byte snapshot id (valid
        // under the id grammar, so a previously stored snapshot stays
        // loadable) used to make every advertised continuation URI exceed the
        // identifier cap. With the compact continuation both the root and the
        // dedicated reader advertise readable URIs, and the dedicated walk
        // runs to completion with no skips, duplicates, or repeated pages.
        let id = "a".repeat(2007);
        let m = snapshot_with_id(&id);
        let catalog = served_catalog(&m);
        let all_keys = catalog.keys();

        // The root catalog's advertised continuation is within the cap.
        let view = catalog_resource_view(&m, &catalog, None, None, as_of(), threshold(), 0)
            .expect("the long-id catalog builds");
        assert!(view.truncated, "the bundled catalog page is truncated");
        let root_uri = view
            .next_page_uri
            .clone()
            .expect("a truncated catalog advertises the next-page URI");
        assert!(
            root_uri.len() <= MAX_IDENTIFIER_BYTES,
            "the root continuation is within the identifier cap: {} bytes",
            root_uri.len()
        );

        // The dedicated command-page reader's first page advertises the same
        // bounded form.
        let base = command_page_uri(m.body.snapshot_id.as_str());
        let page = read_command_page(&catalog, &m, &base, 0).expect("the first page reads");
        assert!(page.truncated, "the dedicated page is truncated");
        assert!(
            page.next_page_uri
                .as_deref()
                .is_some_and(|uri| uri.len() <= MAX_IDENTIFIER_BYTES),
            "the dedicated continuation is within the identifier cap"
        );

        // The root continuation resumes exactly where the root stopped.
        let page2 = read_command_page(&catalog, &m, &root_uri, 0)
            .expect("the root continuation is readable");
        assert_eq!(
            page2.commands[0].key,
            all_keys[view.commands.len()],
            "the root continuation resumes after the emitted prefix"
        );

        // The dedicated walk from the base runs to completion: every
        // advertised URI stays within the cap, the concatenated keys
        // reproduce the catalog order exactly (no skips, duplicates, or
        // repeated pages), and the final page carries no continuation of
        // either form.
        let mut walked: Vec<String> = Vec::new();
        let mut uri = base.clone();
        let last;
        loop {
            let p = read_command_page(&catalog, &m, &uri, 0)
                .unwrap_or_else(|err| panic!("'{uri}' must read: {err:?}"));
            for entry in &p.commands {
                assert!(
                    !walked.contains(&entry.key),
                    "no duplicate across pages: {}",
                    entry.key
                );
                walked.push(entry.key.clone());
            }
            match p.next_page_uri {
                Some(next) => {
                    assert!(
                        next.len() <= MAX_IDENTIFIER_BYTES,
                        "every advertised continuation is within the cap: {} bytes",
                        next.len()
                    );
                    uri = next;
                }
                None => {
                    last = p;
                    break;
                }
            }
        }
        assert_eq!(
            walked, all_keys,
            "the walk reproduces the catalog order exactly"
        );
        assert!(
            last.next_cursor.is_none(),
            "the final page carries no raw continuation"
        );
        assert!(
            last.next_page_uri.is_none(),
            "the final page carries no continuation URI"
        );
    }

    #[test]
    fn the_continuation_guard_fires_when_the_uri_would_exceed_the_cap() {
        // The deliberate documented boundary (issue #206): a 4,000-byte
        // snapshot id is valid under the id grammar and the base URI itself
        // fits the cap, but the concrete continuation URI does not — so the
        // dedicated read surfaces the bounded `ContinuationUriTooLarge`
        // (byte counts only, never the raw id) and the root read surfaces the
        // bounded `AppError`, instead of publishing a link this same server
        // would reject.
        let id = "b".repeat(4000);
        let m = snapshot_with_id(&id);
        let catalog = served_catalog(&m);
        let base = command_page_uri(m.body.snapshot_id.as_str());
        assert!(
            base.len() <= MAX_IDENTIFIER_BYTES,
            "the base URI itself fits the cap: {} bytes",
            base.len()
        );
        let err = read_command_page(&catalog, &m, &base, 0)
            .expect_err("the over-cap continuation is rejected");
        match err {
            CommandPageError::ContinuationUriTooLarge {
                uri_bytes,
                snapshot_id_bytes,
            } => {
                assert_eq!(snapshot_id_bytes, 4000, "the id byte count is reported");
                assert!(
                    uri_bytes > MAX_IDENTIFIER_BYTES,
                    "the reported URI exceeds the cap: {uri_bytes}"
                );
            }
            other => panic!("expected the continuation guard, got {other:?}"),
        }
        let root_err = catalog_resource_view(&m, &catalog, None, None, as_of(), threshold(), 0)
            .expect_err("the over-cap root continuation is rejected");
        // The root layer maps it to a bounded `AppError` whose message names
        // the byte counts only — never the raw snapshot id.
        use crate::mcp::protocol_error::ProtocolError;
        let message = root_err.message();
        assert!(
            message.contains("4000"),
            "the message names the id byte count: {message}"
        );
        assert!(
            !message.contains("bbbb"),
            "the message never echoes the raw snapshot id: {message}"
        );
    }

    #[test]
    fn the_command_page_read_serves_the_first_byte_bounded_page() {
        // The served catalog's first page: an ordered prefix of the catalog,
        // every entry carrying its key, purpose, and source references, the
        // measured payload within the envelope-subtracted budget, and both
        // continuations when truncated.
        let m = snapshot();
        let catalog = served_catalog(&m);
        let base = command_page_uri(m.body.snapshot_id.as_str());
        let view = read_command_page(&catalog, &m, &base, 0).expect("the first page reads");

        assert!(!view.commands.is_empty(), "the first page is non-empty");
        for entry in &view.commands {
            assert!(!entry.key.is_empty(), "each entry has a key");
            assert!(!entry.purpose.is_empty(), "each entry has a purpose");
            assert!(
                !entry.upstream_sections.is_empty(),
                "each entry cites its upstream sections (source references)"
            );
        }
        let keys: Vec<String> = view.commands.iter().map(|e| e.key.clone()).collect();
        let all = catalog.keys();
        assert!(
            all.starts_with(&keys),
            "the first page is an ordered prefix of the catalog"
        );
        assert!(
            keys.len() < all.len(),
            "the served catalog byte-splits: the first page stops before the end"
        );
        // Truncated, with both continuations: the raw token and the concrete
        // URI that carries it percent-encoded.
        assert!(view.truncated, "the page is truncated");
        assert!(
            view.next_cursor.is_some(),
            "a truncated page carries the raw token"
        );
        let next_uri = view
            .next_page_uri
            .clone()
            .expect("a truncated page carries the concrete next-page URI");
        assert!(
            next_uri.starts_with(&base),
            "the continuation URI extends the base URI: {next_uri}"
        );
        assert!(
            next_uri.contains("?cursor="),
            "the continuation carries the cursor"
        );
        // The measured payload fits the envelope-subtracted budget, and the
        // two plus the envelope are exactly the cap.
        assert!(
            command_page_payload_bytes(&view) <= command_page_payload_budget(0),
            "the page fits the payload budget"
        );
        assert_eq!(
            command_page_payload_budget(0) + COMMAND_PAGE_ENVELOPE_BYTES,
            MAX_RESPONSE_BYTES,
            "the budget and envelope account for the whole cap"
        );
    }

    #[test]
    fn walking_command_pages_by_uri_reproduces_the_catalog_in_order() {
        // AC: a client follows *only* the returned `next_page_uri` — never
        // re-deriving a cursor — and reads the full catalog in order: no gaps,
        // no duplicates, no repeats; every entry keeps its purpose and source
        // references; the final page carries no continuation.
        let m = snapshot();
        let catalog = served_catalog(&m);
        let expected = catalog.keys();
        let base = command_page_uri(m.body.snapshot_id.as_str());

        let mut seen: Vec<String> = Vec::new();
        let mut uri = base.clone();
        let mut pages = 0;
        loop {
            let view = read_command_page(&catalog, &m, &uri, 0)
                .unwrap_or_else(|e| panic!("the advertised URI '{uri}' must read: {e}"));
            for entry in &view.commands {
                assert!(!entry.purpose.is_empty(), "each entry keeps its purpose");
                assert!(
                    !entry.upstream_sections.is_empty(),
                    "each entry keeps its source references"
                );
                seen.push(entry.key.clone());
            }
            // Every page's measured payload fits the cap with its envelope.
            assert!(
                command_page_payload_bytes(&view) <= command_page_payload_budget(0),
                "page {pages} fits the payload budget"
            );
            pages += 1;
            assert!(
                pages <= 64,
                "the catalog paginates in a bounded number of pages"
            );
            match (&view.next_page_uri, view.truncated) {
                (Some(next), true) => {
                    assert!(
                        view.next_cursor.is_some(),
                        "a truncated page carries both continuations"
                    );
                    uri = next.clone();
                }
                (None, false) => {
                    assert!(
                        view.next_cursor.is_none(),
                        "the final page carries no continuation"
                    );
                    break;
                }
                (other, truncated) => {
                    panic!("inconsistent continuation: {other:?}, truncated={truncated}")
                }
            }
        }
        assert_eq!(
            seen, expected,
            "the walked pages equal the full catalog in order"
        );
        assert!(
            pages >= 2,
            "the served corpus byte-splits into at least two pages"
        );
        // No key appears twice across pages.
        let mut sorted = seen.clone();
        sorted.sort();
        let mut deduped = sorted.clone();
        deduped.dedup();
        assert_eq!(deduped, sorted, "no key is repeated across pages");
    }

    #[test]
    fn an_unpageable_entry_yields_a_bounded_typed_rejection() {
        // A single entry larger than the payload budget can never be carried:
        // surface a bounded, typed rejection — never a silent drop, never an
        // empty repeated page.
        let m = snapshot();
        let purpose = "x".repeat(command_page_payload_budget(0) + 1024);
        let catalog = CommandCatalog::from_entries(vec![synthetic_entry("cargo huge", &purpose)]);
        let base = command_page_uri(m.body.snapshot_id.as_str());
        let err = read_command_page(&catalog, &m, &base, 0)
            .expect_err("an unpageable entry is rejected, not silently dropped");
        match &err {
            CommandPageError::EntryTooLarge { key } => {
                assert_eq!(key, "cargo huge", "the rejection names the entry");
            }
            other => panic!("expected EntryTooLarge, got {other:?}"),
        }
        // The message is bounded: it names the key and the cap, and never the
        // purpose text or an internal path.
        let msg = err.to_string();
        assert!(msg.contains("cargo huge"), "the message names the entry");
        assert!(
            msg.contains(&MAX_RESPONSE_BYTES.to_string()),
            "the message names the cap"
        );
        assert!(!msg.contains(&purpose), "the purpose text is never echoed");
        assert!(
            msg.len() < 512,
            "the message stays bounded, got {} bytes",
            msg.len()
        );
        // Internal class: an operational condition of the corpus, not caller
        // input.
        assert_eq!(err.error_class(), ErrorClass::Internal);
    }

    #[test]
    fn a_later_unpageable_entry_keeps_the_earlier_page_and_rejects_itself() {
        // The greedy fill keeps the pages that *do* fit and advances the
        // continuation past them; the unpageable entry is then rejected on its
        // own page read — the walk stops with a typed error, never an empty
        // repeated page.
        let m = snapshot();
        let small = synthetic_entry("cargo small", "a small purpose");
        let big = synthetic_entry(
            "cargo big",
            &"x".repeat(command_page_payload_budget(0) + 1024),
        );
        let catalog = CommandCatalog::from_entries(vec![small, big]);
        let base = command_page_uri(m.body.snapshot_id.as_str());
        // Page 1 carries the small entry and advances the continuation.
        let page = read_command_page(&catalog, &m, &base, 0).expect("the first page reads");
        assert_eq!(page.commands.len(), 1, "the fitting entry is served");
        assert_eq!(page.commands[0].key, "cargo small");
        assert!(page.truncated, "the page knows more entries follow");
        let next_uri = page.next_page_uri.clone().expect("the continuation URI");
        // Page 2: the only remaining entry is unpageable — typed rejection.
        let err = read_command_page(&catalog, &m, &next_uri, 0)
            .expect_err("the unpageable entry is rejected");
        assert!(
            matches!(err, CommandPageError::EntryTooLarge { ref key } if key == "cargo big"),
            "the rejection names the unpageable entry, got {err:?}"
        );
    }

    #[test]
    fn the_root_catalog_next_page_uri_is_present_iff_truncated() {
        let m = snapshot();
        // Truncated (the default page of the many-key catalog): the concrete
        // continuation URI is advertised, it is exactly the read the
        // command-page reader serves, and it resumes after the first page.
        let view = catalog_resource_view(&m, &catalog(), None, None, as_of(), threshold(), 0)
            .expect("the catalog builds");
        assert!(view.truncated, "the bundled catalog page is truncated");
        let next_uri = view
            .next_page_uri
            .clone()
            .expect("a truncated catalog advertises the next-page URI");
        assert!(
            next_uri.starts_with(&command_page_uri(m.body.snapshot_id.as_str())),
            "the advertised URI extends the command-catalog URI"
        );
        assert!(
            next_uri.contains("?cursor="),
            "the advertised URI carries the cursor"
        );
        // The advertised URI parses, its cursor verifies against the catalog
        // binding, and reading it returns the next page.
        let parsed = parse_command_page_uri(&next_uri).expect("the advertised URI is canonical");
        let token = parsed
            .cursor_token
            .as_deref()
            .expect("the advertised URI carries a cursor");
        let offset = verify_catalog_cursor(token, &m.body.snapshot_id)
            .expect("the advertised cursor verifies against the catalog binding");
        assert_eq!(
            offset,
            view.commands.len(),
            "the continuation resumes after the advertised page"
        );
        let page2 =
            read_command_page(&catalog(), &m, &next_uri, 0).expect("the advertised URI reads");
        assert!(!page2.commands.is_empty(), "the next page is non-empty");
        assert_ne!(
            page2.commands[0].key, view.commands[0].key,
            "the next page advances past the first page"
        );

        // Non-truncated (a small catalog under the limit): the field is
        // absent — present *iff* truncated.
        let small = CommandCatalog::from_entries(vec![
            synthetic_entry("cargo a", "first"),
            synthetic_entry("cargo b", "second"),
            synthetic_entry("cargo c", "third"),
        ]);
        let full = catalog_resource_view(&m, &small, Some(5), None, as_of(), threshold(), 0)
            .expect("the small catalog builds");
        assert!(!full.truncated, "a three-entry catalog is not truncated");
        assert!(
            full.next_page_uri.is_none(),
            "a non-truncated catalog omits the next-page URI"
        );
        assert!(
            full.next_cursor.is_none(),
            "a non-truncated catalog omits the cursor"
        );
    }

    #[test]
    fn the_command_page_read_is_deterministic() {
        // Two reads of the same inputs are byte-identical: an immutable
        // snapshot yields a fixed page.
        let m = snapshot();
        let catalog = served_catalog(&m);
        let base = command_page_uri(m.body.snapshot_id.as_str());
        let a = read_command_page(&catalog, &m, &base, 0).expect("the first read");
        let b = read_command_page(&catalog, &m, &base, 0).expect("the second read");
        assert_eq!(
            serde_json::to_string(&a).expect("serialise"),
            serde_json::to_string(&b).expect("serialise"),
            "two reads of the same inputs are byte-identical"
        );
    }

    #[test]
    fn the_command_page_reader_rejects_foreign_and_malformed_cursors() {
        let m = snapshot();
        let catalog = served_catalog(&m);
        let sid = &m.body.snapshot_id;
        let base = command_page_uri(sid.as_str());

        // A cursor minted for another operation cannot continue the catalog.
        let wrong_op = Cursor::mint(Operation::Search, &FilterKey::all(), None, sid, 0).to_token();
        let uri = command_page_uri_continuation(sid.as_str(), &wrong_op);
        let err =
            read_command_page(&catalog, &m, &uri, 0).expect_err("a wrong-op cursor is rejected");
        match &err {
            CommandPageError::Cursor(CursorError::Mismatch { field, .. }) => {
                assert_eq!(
                    *field,
                    MismatchField::Operation,
                    "the operation mismatch is named"
                );
            }
            other => panic!("expected an operation mismatch, got {other:?}"),
        }

        // A cursor minted under another snapshot cannot continue this one.
        let foreign = SnapshotId::new("other-snapshot").expect("a valid foreign snapshot id");
        let wrong_snap =
            Cursor::mint(Operation::Catalog, &FilterKey::all(), None, &foreign, 0).to_token();
        let uri = command_page_uri_continuation(sid.as_str(), &wrong_snap);
        let err = read_command_page(&catalog, &m, &uri, 0)
            .expect_err("a wrong-snapshot cursor is rejected");
        match &err {
            CommandPageError::Cursor(CursorError::Mismatch { field, .. }) => {
                assert_eq!(
                    *field,
                    MismatchField::Snapshot,
                    "the snapshot mismatch is named"
                );
            }
            other => panic!("expected a snapshot mismatch, got {other:?}"),
        }

        // A URI naming a foreign snapshot is the snapshot mismatch — checked
        // before any cursor parsing, so even a well-formed cursor for the
        // active snapshot is reported as the URI's own snapshot mismatch.
        let foreign_uri = command_page_uri(foreign.as_str());
        let err = read_command_page(&catalog, &m, &foreign_uri, 0)
            .expect_err("a foreign-snapshot URI is rejected");
        assert!(
            matches!(err, CommandPageError::MismatchedSnapshot { .. }),
            "a foreign-snapshot URI is a mismatch, got {err:?}"
        );
        let active_cursor =
            Cursor::mint(Operation::Catalog, &FilterKey::all(), None, sid, 0).to_token();
        let foreign_with_cursor = command_page_uri_continuation(foreign.as_str(), &active_cursor);
        let err = read_command_page(&catalog, &m, &foreign_with_cursor, 0)
            .expect_err("a foreign-snapshot URI with a cursor is still a mismatch");
        assert!(
            matches!(err, CommandPageError::MismatchedSnapshot { .. }),
            "the snapshot binding is checked before the cursor, got {err:?}"
        );
        // The same precedence holds for the compact shape (issue #206): its
        // token carries no snapshot field, so the URI-path snapshot check is
        // the only binding — a well-formed compact cursor on a foreign-snapshot
        // URI must still be reported as the URI's own mismatch, never resumed.
        // This pins the precondition `verify_catalog_cursor` documents: its
        // compact branch is only ever reached with the path snapshot already
        // verified.
        let compact =
            CatalogCursor::mint(Operation::Catalog, &FilterKey::all(), None, 0).to_token();
        let foreign_with_compact = command_page_uri_continuation(foreign.as_str(), &compact);
        let err = read_command_page(&catalog, &m, &foreign_with_compact, 0)
            .expect_err("a foreign-snapshot URI with a compact cursor is still a mismatch");
        assert!(
            matches!(err, CommandPageError::MismatchedSnapshot { .. }),
            "the path snapshot is checked before the compact cursor, got {err:?}"
        );

        // A raw (unencoded) non-cursor token is a malformed cursor.
        let uri = format!("{base}?cursor=not-a-cursor");
        let err = read_command_page(&catalog, &m, &uri, 0).expect_err("garbage is rejected");
        assert!(
            matches!(err, CommandPageError::Cursor(CursorError::Malformed(_))),
            "garbage is Malformed, got {err:?}"
        );

        // A percent-encoded garbage token decodes and is still malformed.
        let uri = command_page_uri_continuation(sid.as_str(), "not a \"cursor\"");
        let err =
            read_command_page(&catalog, &m, &uri, 0).expect_err("encoded garbage is rejected");
        assert!(
            matches!(err, CommandPageError::Cursor(CursorError::Malformed(_))),
            "encoded garbage is Malformed, got {err:?}"
        );
    }

    #[test]
    fn the_command_page_errors_map_to_version_aware_protocol_errors() {
        // The [048] contract maps each variant to its version-aware code:
        // malformed/foreign are caller-input problems (INVALID_PARAMS), a
        // cursor error delegates to `CursorError`'s own class, and an
        // unpageable entry or an over-cap continuation URI (issue #206) is
        // an operational condition (INTERNAL_ERROR).
        use rmcp::model::ProtocolVersion;
        let version = Some(&ProtocolVersion::V_2025_11_25);

        let malformed = CommandPageError::MalformedUri {
            uri: "bad".to_string(),
        };
        assert_eq!(malformed.error_class(), ErrorClass::InvalidParams);
        assert_eq!(
            malformed.protocol_error(version).code,
            ErrorCode::INVALID_PARAMS
        );

        let foreign = CommandPageError::MismatchedSnapshot {
            uri: "bad".to_string(),
        };
        assert_eq!(foreign.error_class(), ErrorClass::InvalidParams);
        assert_eq!(
            foreign.protocol_error(version).code,
            ErrorCode::INVALID_PARAMS
        );

        let cursor_err = CommandPageError::Cursor(CursorError::Malformed("x".to_string()));
        assert_eq!(cursor_err.error_class(), ErrorClass::InvalidParams);
        assert_eq!(
            cursor_err.protocol_error(version).code,
            ErrorCode::INVALID_PARAMS
        );

        let too_large = CommandPageError::EntryTooLarge {
            key: "cargo huge".to_string(),
        };
        assert_eq!(too_large.error_class(), ErrorClass::Internal);
        assert_eq!(
            too_large.protocol_error(version).code,
            ErrorCode::INTERNAL_ERROR
        );
        // The data payload carries the server-controlled key.
        let data = too_large.data().expect("the data payload");
        assert_eq!(data["key"], json!("cargo huge"));

        // The over-cap continuation URI (issue #206) is likewise an
        // operational condition (INTERNAL_ERROR): the data payload carries
        // the byte counts only — never the raw snapshot id or the over-cap
        // URI itself.
        let continuation = CommandPageError::ContinuationUriTooLarge {
            uri_bytes: MAX_IDENTIFIER_BYTES + 95,
            snapshot_id_bytes: 4000,
        };
        assert_eq!(continuation.error_class(), ErrorClass::Internal);
        assert_eq!(
            continuation.protocol_error(version).code,
            ErrorCode::INTERNAL_ERROR
        );
        let data = continuation.data().expect("the data payload");
        assert_eq!(data["uri_bytes"], json!(MAX_IDENTIFIER_BYTES + 95));
        assert_eq!(data["snapshot_id_bytes"], json!(4000));
    }
}
