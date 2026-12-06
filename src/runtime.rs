//! Runtime snapshot selection: the *read* side of corpus selection.
//!
//! Task `[029]` (M2), `plan.md` §5 ("Runtime behavior"). Where
//! [`crate::corpus`] is the *write* side (it validates a candidate snapshot and
//! publishes it atomically), this module is the *read* side: on startup it
//! selects the one [`RuntimeSnapshot`] the process will serve for its entire
//! lifetime.
//!
//! The selection rule is the plan's startup behavior:
//!
//! 1. **Prefer the latest valid *local* published snapshot** — the one a prior
//!    `sync` wrote under the configured data directory
//!    ([`crate::corpus::load_published_snapshot`]), gated on the complete-corpus
//!    validation ([`crate::corpus::validate_snapshot`]).
//! 2. **Otherwise fall back to the bundled snapshot** — a validated snapshot
//!    shipped with the binary (`plan.md` §5 "Initial availability: bundle a
//!    validated snapshot … First launch can work without network access"). The
//!    path-based [`load_snapshot`] reads a bundle file; [`load_snapshot_embedded`]
//!    reads the bundle **embedded in the binary** (`crate::bundled::JSON`, the
//!    first-sync fallback `docs/LICENSING.md` §5 makes a fresh install work
//!    offline).
//! 3. **Otherwise fail actionably** — when *neither* source yields a valid
//!    corpus, return [`LoadError::NoValidCorpus`] rather than starting an
//!    apparently-healthy, empty server (`plan.md` §5: "When no valid snapshot
//!    exists, exit with an actionable message … Do not start an apparently
//!    healthy empty server").
//!
//! The result, [`RuntimeSnapshot`], holds its [`SnapshotManifest`] **by value**
//! and is **immutable**: it is built once at startup and held for the process
//! lifetime, with no interior mutability. A later `sync` that publishes a newer
//! snapshot changes the file on disk, but an already-returned `RuntimeSnapshot`
//! keeps its original identities — the plan's "Keep one snapshot fixed for the
//! process lifetime. After sync, restart the server to activate it; no hot
//! reload". This is acceptance criterion 2 of task `[029]`.
//!
//! ## Scope and trust boundary
//!
//! Selection is a pure, offline **read**: it performs **no** network call,
//! **no** command execution, and **no** write to the local corpus. A corrupt,
//! truncated, non-UTF-8, oversized, or absent local snapshot is *read*, never
//! *deleted* or *mutated*, so the last valid corpus is always preserved
//! (`plan.md` §5 "… preserve the last valid corpus" and §9 "Restrict writes to
//! the configured data directory … preserve the last valid snapshot"). Because
//! it reads only local files and never touches the network, two independent
//! calls with the same two paths return equal results — the selection is a pure
//! function of `(data_dir, bundle)`.
//!
//! It does **not** rebuild the search index (`[034]`/M3); the `serve`/`status`
//! wiring (M4) is done by its callers — it only *selects* the snapshot.

use std::fmt;
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};

use crate::corpus::{self, MAX_SNAPSHOT_BYTES, PublishError, check_completeness};
use crate::model::{SchemaError, SnapshotManifest};

/// Where the active [`RuntimeSnapshot`] came from.
///
/// Recording the source (and its on-disk path) is what makes the selection
/// *provenance-carrying* (`plan.md` §5: "snapshot ID, source ID, … provenance"):
/// a consumer can report which corpus it is serving — a freshly synchronized
/// local snapshot or the shipped fallback — without re-deriving it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotSource {
    /// The latest valid snapshot published under the configured data directory
    /// (by a prior `sync`), at `path` (`<data_dir>/corpus/manifest.json`).
    Local {
        /// The on-disk path of the local published snapshot.
        path: PathBuf,
    },
    /// The bundled fallback snapshot shipped with the binary, at `path`.
    ///
    /// Used when the bundle is a separate file on disk (the path-based
    /// [`load_snapshot`] fallback). The binary-shipped bundle is embedded via
    /// `include_str!` and has no on-disk path, so it is reported as
    /// [`SnapshotSource::Embedded`] instead.
    ///
    /// Only the `#[cfg(test)]` [`load_snapshot`] constructs this variant, so the
    /// lib build never builds it; but the production `serve` path matches it
    /// exhaustively to report provenance, so it cannot be `#[cfg(test)]` or
    /// removed. A narrow allow keeps the model exhaustive without a blanket.
    #[allow(dead_code)]
    Bundle {
        /// The on-disk path of the bundled snapshot.
        path: PathBuf,
    },
    /// The bundled fallback snapshot **embedded in the binary** (shipped via
    /// `include_str!`, `plan.md` §5 "Initial availability: bundle a validated
    /// snapshot … First launch can work without network access"). It has no
    /// on-disk path — it is part of the compiled artifact — so it carries none.
    /// Consulted by [`load_snapshot_embedded`] when no local snapshot exists.
    Embedded,
}

/// The one snapshot a process serves for its entire lifetime.
///
/// It holds its [`SnapshotManifest`] **by value** and carries **no** interior
/// mutability: it is built once at startup by [`load_snapshot`] and never
/// mutated. A later `sync` that publishes a newer snapshot changes the file on
/// disk, but an already-returned `RuntimeSnapshot` keeps its original
/// identities — the plan's "Keep one snapshot fixed for the process lifetime
/// … no hot reload". This is exactly why acceptance criterion 2 of task
/// `[029]` holds: publishing a newer snapshot cannot change the identities a
/// held snapshot already reports.
#[derive(Clone, Debug)]
pub struct RuntimeSnapshot {
    /// The fixed snapshot's manifest (the active corpus).
    pub manifest: SnapshotManifest,
    /// Where the manifest came from.
    pub source: SnapshotSource,
    /// Why the preferred local source was *not* served, when this snapshot is a
    /// fallback (the embedded or bundled source): a short, operator-facing reason
    /// naming the local snapshot as absent or present-but-invalid. `None` only
    /// when the local snapshot was served itself (the local-success path), where
    /// there is no fallback to explain; `Some` on the embedded/bundled fallback
    /// paths, where a fallback was served instead of the local. Diagnostics-only
    /// — it never affects which snapshot is served, nor the "no hot reload"
    /// contract.
    pub fallback_reason: Option<String>,
}

/// A failure to select a valid runtime snapshot, each variant actionable.
///
/// No variant is a bare `io::Error`: each carries enough context to tell an
/// operator *what* failed and *what to do next* (`plan.md` §8 "typed errors"
/// and §9 "external input … must not cause an avoidable panic").
#[derive(Debug)]
pub enum LoadError {
    /// Neither the local published snapshot nor (when supplied) the bundled
    /// snapshot yielded a valid corpus. `local` / `bundle` carry a short,
    /// human-readable reason each, or `None` when that source was not attempted
    /// (no data directory, or no bundled snapshot path was given). The
    /// [`Display`](std::fmt::Display) directs the operator to run `sync` — the
    /// "no valid corpus" startup failure `plan.md` §5 calls for, surfaced
    /// instead of starting an apparently-healthy empty server.
    NoValidCorpus {
        /// The local-source reason, when the local source was attempted.
        local: Option<String>,
        /// The bundled-source reason, when a bundled snapshot path was supplied.
        bundle: Option<String>,
    },
    /// A single source failed to yield a valid corpus — an I/O, schema, or
    /// complete-corpus validation failure — with a short `context` naming where
    /// it happened and the underlying [`PublishError`] preserved as the cause,
    /// so the full error chain survives [`Error::source`].
    Source {
        /// A short, human description of the operation that failed.
        context: String,
        /// The underlying failure, preserved for the error chain.
        cause: PublishError,
    },
}

impl LoadError {
    /// Build a [`LoadError::Source`] with a short context and a
    /// [`PublishError`] cause, preserving the full error chain.
    fn source(context: impl Into<String>, cause: PublishError) -> Self {
        Self::Source {
            context: context.into(),
            cause,
        }
    }

    /// A short, human-readable reason this failure represents, used when
    /// [`load_snapshot`] aggregates a per-source failure into
    /// [`LoadError::NoValidCorpus`].
    fn reason(&self) -> String {
        match self {
            Self::Source { context, cause } => format!("{context}: {cause}"),
            Self::NoValidCorpus { .. } => self.to_string(),
        }
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoValidCorpus { local, bundle } => {
                write!(f, "no valid corpus is available")?;
                if let Some(reason) = local {
                    write!(f, " (local published snapshot: {reason})")?;
                }
                match bundle {
                    Some(reason) => write!(f, " (bundled snapshot: {reason})")?,
                    None => write!(f, " (no bundled snapshot was provided)")?,
                }
                write!(
                    f,
                    ". Run `rust-docs-mcp sync` to download and publish a local snapshot, or restore the bundled fallback."
                )
            }
            Self::Source { context, cause } => write!(f, "{context}: {cause}"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source { cause, .. } => Some(cause),
            Self::NoValidCorpus { .. } => None,
        }
    }
}

/// Select the fixed runtime snapshot, preferring a valid local published
/// snapshot and falling back to the bundled snapshot.
///
/// This is the read side of snapshot selection (`plan.md` §5). It runs three
/// steps, in order:
///
/// 1. **Local** — read and validate the snapshot published under `data_dir` by a
///    prior `sync` ([`crate::corpus::load_published_snapshot`] for the read,
///    [`crate::corpus::validate_snapshot`] for the complete-corpus gate). A
///    read failure (absent / corrupt / truncated / non-UTF-8 / oversized) or a
///    validation failure records a short reason and falls through.
/// 2. **Bundle** — when `bundle` is `Some`, read and validate the bundled
///    snapshot at that path with the same gates.
/// 3. **Fail** — when neither source yields a valid corpus, return
///    [`LoadError::NoValidCorpus`] with both reasons. An empty or
///    apparently-healthy snapshot is **never** returned.
///
/// The result is **immutable** and **fixed for the process lifetime**: the
/// returned [`RuntimeSnapshot`] owns its manifest by value, so a later `sync`
/// that publishes a newer snapshot to the same `data_dir` cannot change the
/// identities this snapshot reports. The selection is a pure function of the two
/// paths — it makes **no** network call and performs **no** write, so it never
/// deletes or mutates the local corpus.
#[cfg(test)]
pub fn load_snapshot(data_dir: &Path, bundle: Option<&Path>) -> Result<RuntimeSnapshot, LoadError> {
    // Step 1: the latest *complete* local published snapshot is the preferred
    // source. A read, validation, or *completeness* failure records a short
    // reason and falls through to the bundled fallback (issue #151: a degraded
    // local corpus must never displace a valid bundle).
    let local = match load_local(data_dir) {
        Ok(manifest) => match gate_completeness(Ok(manifest), "local snapshot") {
            Ok(manifest) => {
                return Ok(RuntimeSnapshot {
                    manifest,
                    source: SnapshotSource::Local {
                        path: corpus::published_snapshot_path(data_dir),
                    },
                    // The local snapshot was served, so there is no fallback to explain.
                    fallback_reason: None,
                });
            }
            Err(err) => Some(err.reason()),
        },
        Err(err) => Some(err.reason()),
    };

    // Step 2: the bundled fallback, gated on completeness, consulted only when a
    // bundle path was given.
    let bundle = match bundle {
        Some(path) => match load_bundle(path) {
            Ok(manifest) => match gate_completeness(Ok(manifest), "bundled snapshot") {
                Ok(manifest) => {
                    return Ok(RuntimeSnapshot {
                        manifest,
                        source: SnapshotSource::Bundle {
                            path: path.to_path_buf(),
                        },
                        // The bundle is a fallback, so record why the local was
                        // not used.
                        fallback_reason: local,
                    });
                }
                Err(err) => Some(err.reason()),
            },
            Err(err) => Some(err.reason()),
        },
        None => None,
    };

    // Step 3: neither source yielded a valid corpus. Never surface an empty or
    // apparently-healthy snapshot — return an actionable, sync-directing error.
    Err(LoadError::NoValidCorpus { local, bundle })
}

/// Read and validate the local published snapshot under `data_dir`.
///
/// Reuses the corpus loader's read + schema/UTF-8/size gate
/// ([`crate::corpus::load_published_snapshot`]), then runs the complete-corpus
/// validation ([`crate::corpus::validate_snapshot`]). The local file is only
/// *read*, so a corrupt or absent snapshot never deletes or mutates it.
fn load_local(data_dir: &Path) -> Result<SnapshotManifest, LoadError> {
    // Read, gated on the schema version, the on-disk size bound, and
    // JSON/UTF-8 integrity. An absent, corrupt, truncated, non-UTF-8, or
    // oversized file fails here — never a panic.
    let manifest = corpus::load_published_snapshot(data_dir)
        .map_err(|cause| LoadError::source("local published snapshot", cause))?;
    // Gate on the complete-corpus validation: a schema-valid but inconsistent
    // corpus (a missing source, a broken cross-reference, …) is rejected here.
    let report = corpus::validate_snapshot(&manifest);
    if !report.is_valid() {
        return Err(LoadError::source(
            "local published snapshot",
            PublishError::Invalid(report),
        ));
    }
    Ok(manifest)
}

/// Read and validate the bundled snapshot at `path`.
///
/// The bundled snapshot is the same compact-JSON format as a published snapshot,
/// so the same gates apply (see [`load_validated_json`]). The bundle is only
/// *read*, so a corrupt or absent bundle never mutates the local corpus.
#[cfg(test)]
fn load_bundle(path: &Path) -> Result<SnapshotManifest, LoadError> {
    let bytes = fs::read(path).map_err(|cause| {
        LoadError::source(
            "bundled snapshot",
            PublishError::io("reading bundled snapshot", cause),
        )
    })?;
    load_validated_json("bundled snapshot", bytes)
}

/// Apply the completeness gate to an already-loaded, schema-valid, and
/// complete-corpus-validated snapshot.
///
/// A snapshot may pass the complete-corpus validation ([`crate::corpus::validate_snapshot`])
/// yet still be an *incomplete production corpus* — one that omits a required
/// collection, cross-reference, or attribution (the #151 bug: a well-formed
/// snapshot with eight source rows but only one collection of content). Such a
/// snapshot is *read, never deleted or mutated*: it is simply not selected, and
/// the reason is returned so the selection can fall through to the next source
/// (a valid bundle) or report it. This is the runtime-side half of the #151
/// fix: a degraded local corpus can never displace a valid bundle.
fn gate_completeness(
    loaded: Result<SnapshotManifest, LoadError>,
    source: &str,
) -> Result<SnapshotManifest, LoadError> {
    let manifest = loaded?;
    let report = check_completeness(&manifest, None);
    if report.is_complete() {
        Ok(manifest)
    } else {
        Err(LoadError::source(source, PublishError::Incomplete(report)))
    }
}

/// Read and validate a bundled snapshot **embedded in the binary**.
///
/// This is the first-sync fallback of `plan.md` §5 / `docs/LICENSING.md` §5:
/// the binary ships a validated snapshot (`crate::bundled::JSON`), so a fresh
/// install serves the Rust toolchain documentation **without any network
/// access**. The selection mirrors [`load_snapshot`] but the fallback source is
/// the in-memory `bundle` bytes rather than a file on disk:
///
/// 1. **Local** — a valid local published snapshot (from a prior `sync`) is
///    preferred; a read/validation failure records a short reason and falls
///    through.
/// 2. **Embedded** — the shipped `bundle` bytes are validated with the same
///    complete-corpus gate and reported as [`SnapshotSource::Embedded`].
/// 3. **Fail** — when neither source yields a valid corpus, return
///    [`LoadError::NoValidCorpus`] with both reasons, directing the operator to
///    `sync`.
///
/// The selection makes **no** network call and performs **no** write, so it
/// never deletes or mutates the local corpus (the last valid snapshot is always
/// preserved). It returns an immutable [`RuntimeSnapshot`] fixed for the process
/// lifetime.
pub fn load_snapshot_embedded(
    data_dir: &Path,
    bundle: &[u8],
) -> Result<RuntimeSnapshot, LoadError> {
    // Step 1: a *complete* local published snapshot, when present, is
    // preferred. A read, validation, or completeness failure records a short
    // reason and falls through (issue #151: a degraded local must not displace
    // the valid embedded bundle).
    let local = match load_local(data_dir) {
        Ok(manifest) => match gate_completeness(Ok(manifest), "local snapshot") {
            Ok(manifest) => {
                return Ok(RuntimeSnapshot {
                    manifest,
                    source: SnapshotSource::Local {
                        path: corpus::published_snapshot_path(data_dir),
                    },
                    // The local snapshot was served, so there is no fallback to explain.
                    fallback_reason: None,
                });
            }
            Err(err) => Some(err.reason()),
        },
        Err(err) => Some(err.reason()),
    };

    // Step 2: the embedded, shipped fallback, validated with the same gate.
    // The local source was not used (a read/validation/completeness failure
    // above), so record *why* for the fallback diagnostic: a presence check
    // distinguishes "no local snapshot present" (a fresh install — refresh with
    // `sync` later) from "a local snapshot is present but could not be loaded,
    // validated, or completed" (corrupt, truncated, non-UTF-8, oversized,
    // inconsistent, or incomplete — fix and `sync`).
    let local_present = corpus::published_snapshot_path(data_dir).exists();
    let embedded = match load_validated_json("bundled (embedded) snapshot", bundle.to_vec()) {
        Ok(manifest) => gate_completeness(Ok(manifest), "bundled (embedded) snapshot"),
        Err(err) => Err(err),
    };
    match embedded {
        // `local` is *borrowed* here, not moved, so the error arm below still
        // owns it for `NoValidCorpus`.
        Ok(manifest) => {
            let fallback_reason = match local.as_ref() {
                Some(reason) if local_present => {
                    Some(format!("local snapshot present but invalid: {reason}"))
                }
                Some(_) => Some("no local snapshot present".to_string()),
                None => None,
            };
            Ok(RuntimeSnapshot {
                manifest,
                source: SnapshotSource::Embedded,
                fallback_reason,
            })
        }
        Err(err) => Err(LoadError::NoValidCorpus {
            local,
            bundle: Some(err.reason()),
        }),
    }
}

/// Validate `bytes` as a snapshot: bound the size, check UTF-8 integrity, parse
/// through the schema-version gate, and run the complete-corpus validation.
///
/// Shared by the path-based ([`load_bundle`]) and embedded
/// ([`load_snapshot_embedded`]) bundle paths so the two fallbacks apply the
/// **identical** gates (`plan.md` §5: the bundled snapshot is "a validated
/// snapshot"). `context` names the source in any diagnostic.
fn load_validated_json(context: &str, bytes: Vec<u8>) -> Result<SnapshotManifest, LoadError> {
    // Bound the size *before* parsing, mirroring the corpus loader: an oversized
    // blob is rejected rather than read into memory.
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(LoadError::source(
            context,
            PublishError::too_large(bytes.len()),
        ));
    }
    // UTF-8 integrity: a corrupt (non-UTF-8) blob must not be misparsed.
    let json = String::from_utf8(bytes).map_err(|err| {
        LoadError::source(
            context,
            PublishError::Schema(SchemaError::Json(format!(
                "{context} is not valid UTF-8: {err}"
            ))),
        )
    })?;
    // Schema gate: the version is checked before the body is trusted.
    let manifest = SnapshotManifest::from_json_str(&json)
        .map_err(|err| LoadError::source(context, PublishError::from(err)))?;
    // Complete-corpus validation, mirroring the local path.
    let report = corpus::validate_snapshot(&manifest);
    if !report.is_valid() {
        return Err(LoadError::source(context, PublishError::Invalid(report)));
    }
    Ok(manifest)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::{self, publish_snapshot};
    use crate::model::{
        AttributionRef, Channel, ChecklistEntry, CommandEntry, CommandKey, CorpusHash,
        ManifestBody, Release, SchemaVersion, SectionBuilder, SnapshotId, SnapshotManifest, Source,
        SourceId, Timestamp, Url, ValidationSummary,
    };
    use crate::registry::SourceCollection;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// One `Source` per required collection, with a single recorded document URL.
    ///
    /// Mirrors `crate::corpus::tests::source_for`: the `id` is the collection's
    /// canonical id (always URI-safe, so it always builds a [`SourceId`]) and the
    /// remaining fields carry a valid, non-empty shape.
    fn source_for(collection: SourceCollection) -> Source {
        let id = collection.id();
        Source {
            id: SourceId::new(id).expect("a registry id must build a SourceId"),
            title: collection.title().to_string(),
            entry_url: Url::new(collection.entry_url())
                .expect("a registry entry URL must be valid"),
            document_urls: vec![
                Url::new(collection.entry_url()).expect("a registry entry URL must be valid"),
            ],
            last_checked: None,
            fetched_at: Timestamp::new("2026-10-30T00:00:00Z").unwrap(),
            upstream_modified: None,
            etag: None,
            content_hash: CorpusHash::compute(b"fixture"),
            release: Release::channel_only(Channel::Stable),
            parser: "test/1".into(),
        }
    }

    /// A *complete*, valid snapshot carrying the given `snapshot_id`: every one
    /// of the eight sources carries at least one section, plus a nonempty
    /// checklist, a nonempty command catalog, a nonempty lint catalog, and an
    /// attribution record per source. It passes both
    /// [`crate::corpus::validate_snapshot`] (well-formed) and
    /// [`crate::corpus::check_completeness`] (a complete production corpus), so
    /// it is selectable by [`load_snapshot`].
    fn valid_snapshot(snapshot_id: &str) -> SnapshotManifest {
        // Enough well-formed sections per source to carry the required-topic
        // inventory (issue #170), built through `SectionBuilder` so each id and
        // content hash is the consistent, recomputed value the validator
        // requires. A complete corpus needs every source above its required-topic
        // minimum, so each of the eight sources gets its required chapters/families.
        let mut sections = Vec::new();
        for collection in SourceCollection::ALL {
            let id = collection.id();
            let minimum = crate::corpus::required_topic_minimum(collection);
            (0..minimum.max(1)).for_each(|n| {
                let mut builder = SectionBuilder::new(
                    SourceId::new(id).unwrap(),
                    collection.title(),
                    format!("{id}/chapter-{n}"),
                    Url::new(collection.entry_url()).unwrap(),
                    format!("# {}\n\nThe {id} collection's content.", collection.title()),
                );
                // The clippy collection carries the lint catalog, so a complete
                // corpus has at least one section with lint identifiers.
                if collection == SourceCollection::Clippy {
                    builder = builder.lint_ids(["clippy::unwrap_used"]);
                }
                sections.push(
                    builder
                        .anchor(format!("chapter-{n}"))
                        .build()
                        .expect("a well-formed section builds"),
                );
            });
        }
        // Every source has a section, so the first is safe to use as the target
        // of the cross-references below.
        let first_id = sections[0].id.clone();

        SnapshotManifest {
            schema_version: SchemaVersion::CURRENT,
            body: ManifestBody {
                snapshot_id: SnapshotId::new(snapshot_id).expect("a valid snapshot id"),
                created_at: Timestamp::new("2026-10-30T00:00:00Z").unwrap(),
                parser_version: "test/1".into(),
                sources: SourceCollection::ALL
                    .iter()
                    .copied()
                    .map(source_for)
                    .collect(),
                sections,
                // A nonempty checklist whose entry resolves to a real section.
                checklist: vec![ChecklistEntry {
                    code: "C-CONV".into(),
                    title: "Prefer `From`/`Into`".into(),
                    category: "Conversions and From".into(),
                    location: "Conversions and From#C-CONV".into(),
                    explanation_sections: vec![first_id.clone()],
                }],
                // A nonempty command catalog whose entry resolves to a real
                // section.
                commands: vec![CommandEntry {
                    key: CommandKey::new("cargo build").unwrap(),
                    purpose: "Compile the project".into(),
                    upstream_sections: vec![first_id],
                    syntax: vec!["cargo build [OPTIONS]".into()],
                    examples: vec![],
                    prerequisites: vec![],
                    compatibility: vec![],
                    effect_notes: vec![],
                }],
                validation: ValidationSummary::default(),
                // An attribution record per source, so every source with content
                // carries its license and citation.
                attribution: SourceCollection::ALL
                    .iter()
                    .copied()
                    .map(|c| AttributionRef {
                        source: SourceId::new(c.id()).unwrap(),
                        licenses: vec!["MIT OR Apache-2.0".into()],
                        repository: "https://github.com/rust-lang/rust".into(),
                        required_notice: String::new(),
                    })
                    .collect(),
            },
        }
    }

    /// A well-formed but *incomplete* snapshot — the exact #151 bug shape: all
    /// eight source rows but only one collection of content, and no checklist,
    /// no command catalog, no lint catalog, no attribution. It passes
    /// [`crate::corpus::validate_snapshot`] (a schema-validated load accepts it)
    /// yet fails [`crate::corpus::check_completeness`], so the selection must
    /// not prefer it over a valid bundle.
    fn incomplete_snapshot(snapshot_id: &str) -> SnapshotManifest {
        let section = SectionBuilder::new(
            SourceId::new("style-guide").unwrap(),
            "The style guide",
            "naming",
            Url::new("https://doc.rust-lang.org/style/naming.html").unwrap(),
            "# Naming\n\nNames should be clear and descriptive.",
        )
        .anchor("top")
        .build()
        .expect("a well-formed section builds");
        SnapshotManifest {
            schema_version: SchemaVersion::CURRENT,
            body: ManifestBody {
                snapshot_id: SnapshotId::new(snapshot_id).expect("a valid snapshot id"),
                created_at: Timestamp::new("2026-10-30T00:00:00Z").unwrap(),
                parser_version: "test/1".into(),
                sources: SourceCollection::ALL
                    .iter()
                    .copied()
                    .map(source_for)
                    .collect(),
                sections: vec![section],
                checklist: vec![],
                commands: vec![],
                validation: ValidationSummary::default(),
                attribution: vec![],
            },
        }
    }

    /// A schema-valid but *invalid* snapshot: the same shape as
    /// [`valid_snapshot`] with its sources cleared, so it misses all eight
    /// required collections and fails complete-corpus validation.
    fn invalid_snapshot() -> SnapshotManifest {
        let mut snap = valid_snapshot("rust-docs-invalid");
        snap.body.sources.clear();
        snap
    }

    /// A RAII guard that removes its directory on drop, so a test's temp files
    /// never leak and no real user data directory is ever touched.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// Create a fresh, unique directory under the OS temp dir.
    fn temp_dir() -> TempDir {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rust-docs-mcp-runtime-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create the temp dir");
        TempDir(path)
    }

    /// Write the compact JSON of `manifest` to `path` (a bundled snapshot file).
    fn write_bundle(path: &Path, manifest: &SnapshotManifest) {
        fs::write(
            path,
            manifest
                .to_json_string()
                .expect("a valid snapshot serializes"),
        )
        .expect("write the bundle file");
    }

    /// Write raw `bytes` to `path` (a corrupt snapshot file).
    fn write_bytes(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).expect("write the corrupt file");
    }

    /// Write a corrupt local snapshot directly at the published path.
    fn corrupt_local(data_dir: &Path, bytes: &[u8]) {
        let local_path = corpus::published_snapshot_path(data_dir);
        fs::create_dir_all(local_path.parent().expect("the corpus dir has a parent"))
            .expect("create the corpus dir");
        write_bytes(&local_path, bytes);
    }

    // -- Acceptance criterion 1: a valid corpus, local preferred over bundle. --

    /// **AC1a**: a valid local snapshot is preferred; a valid bundle is never
    /// consulted.
    #[test]
    fn a_valid_local_snapshot_is_preferred_over_the_bundle() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        // A valid local published snapshot.
        publish_snapshot(&data_dir, &valid_snapshot("rust-docs-local"))
            .expect("the local snapshot must publish");
        // A valid bundle too — it must not be consulted when the local is valid.
        write_bundle(&bundle, &valid_snapshot("rust-docs-bundle"));

        let rt = load_snapshot(&data_dir, Some(&bundle)).expect("a valid local must load");

        // The source is the local published snapshot, at the fixed path, and its
        // identity is the local's — never the bundle's (the bundle was not
        // consulted).
        assert_eq!(
            rt.source,
            SnapshotSource::Local {
                path: corpus::published_snapshot_path(&data_dir)
            },
        );
        assert_eq!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-local");
        assert_ne!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-bundle");
    }

    /// **AC1b**: a corrupt local falls back to a valid bundle.
    #[test]
    fn a_corrupt_local_falls_back_to_the_bundle() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        corrupt_local(&data_dir, b"this is not a snapshot");
        write_bundle(&bundle, &valid_snapshot("rust-docs-bundle"));

        let rt = load_snapshot(&data_dir, Some(&bundle)).expect("the bundle must load");

        assert_eq!(rt.source, SnapshotSource::Bundle { path: bundle },);
        assert_eq!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-bundle");
    }

    /// **AC1c**: a corrupt local with no bundle is an actionable
    /// `NoValidCorpus` whose `Display` directs the operator to run `sync`.
    #[test]
    fn a_corrupt_local_with_no_bundle_is_no_valid_corpus() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");

        corrupt_local(&data_dir, b"corrupt, not json");

        let err = load_snapshot(&data_dir, None).expect_err("no valid corpus must fail");
        // Compute the full `Display` first; matching by reference below keeps
        // `err` available for that message.
        let message = err.to_string();
        match &err {
            LoadError::NoValidCorpus { local, bundle } => {
                assert!(local.is_some(), "the local reason must be recorded");
                assert!(
                    bundle.is_none(),
                    "no bundle was supplied, so no bundle reason"
                );
                // Actionable: directs the operator to run `sync`.
                assert!(
                    message.to_lowercase().contains("sync"),
                    "the message must direct the operator to sync: {message}"
                );
            }
            other => panic!("expected NoValidCorpus, got {other:?}"),
        }
    }

    /// **AC1d**: an absent local falls back to a valid bundle.
    #[test]
    fn an_absent_local_falls_back_to_the_bundle() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data"); // no corpus dir, no published file
        let bundle = tmp.0.join("bundle.json");

        write_bundle(&bundle, &valid_snapshot("rust-docs-bundle"));

        let rt = load_snapshot(&data_dir, Some(&bundle))
            .expect("the bundle must load when the local is absent");

        assert_eq!(rt.source, SnapshotSource::Bundle { path: bundle },);
        assert_eq!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-bundle");
    }

    /// **AC1e**: an absent local with no bundle is an actionable
    /// `NoValidCorpus`.
    #[test]
    fn an_absent_local_with_no_bundle_is_no_valid_corpus() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");

        let err = load_snapshot(&data_dir, None).expect_err("absent local + no bundle must fail");
        let message = err.to_string();
        match &err {
            LoadError::NoValidCorpus { local, bundle } => {
                assert!(local.is_some(), "the local reason must be recorded");
                assert!(
                    bundle.is_none(),
                    "no bundle was supplied, so no bundle reason"
                );
                assert!(
                    message.to_lowercase().contains("sync"),
                    "the message must direct the operator to sync: {message}"
                );
            }
            other => panic!("expected NoValidCorpus, got {other:?}"),
        }
    }

    /// **AC1f**: a corrupt bundle does not clobber a valid local — the local is
    /// returned and the bundle is never consulted.
    #[test]
    fn a_corrupt_bundle_does_not_clobber_a_valid_local() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        publish_snapshot(&data_dir, &valid_snapshot("rust-docs-local"))
            .expect("the local must publish");
        write_bytes(&bundle, b"not a snapshot at all");

        let rt = load_snapshot(&data_dir, Some(&bundle))
            .expect("the valid local must load despite a corrupt bundle");

        assert_eq!(
            rt.source,
            SnapshotSource::Local {
                path: corpus::published_snapshot_path(&data_dir)
            },
        );
        assert_eq!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-local");
    }

    /// When *both* sources fail validation (schema-valid but inconsistent), the
    /// selection is a `NoValidCorpus` that records *both* reasons. This exercises
    /// the per-source validation-failure path for both the local and the bundle.
    #[test]
    fn both_sources_invalid_is_no_valid_corpus_with_both_reasons() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        // A local that is schema-valid JSON but fails validation (no sources).
        corrupt_local(
            &data_dir,
            invalid_snapshot().to_json_string().unwrap().as_bytes(),
        );
        // A bundled snapshot that is schema-valid JSON but fails validation too.
        write_bundle(&bundle, &invalid_snapshot());

        let err = load_snapshot(&data_dir, Some(&bundle)).expect_err("neither source is valid");
        let message = err.to_string();
        match &err {
            LoadError::NoValidCorpus { local, bundle } => {
                assert!(
                    local.is_some(),
                    "the local reason must be recorded: {local:?}"
                );
                assert!(
                    bundle.is_some(),
                    "the bundle reason must be recorded: {bundle:?}"
                );
                assert!(
                    message.to_lowercase().contains("sync"),
                    "the message must direct the operator to sync: {message}"
                );
            }
            other => panic!("expected NoValidCorpus, got {other:?}"),
        }
    }

    /// A non-UTF-8 bundle must not panic: it is rejected and (with no valid
    /// local) surfaces as `NoValidCorpus`.
    #[test]
    fn a_non_utf8_bundle_does_not_panic_and_falls_back() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        write_bytes(&bundle, &[0xff_u8, 0xfe, 0x00, 0x01]);

        let err =
            load_snapshot(&data_dir, Some(&bundle)).expect_err("a non-UTF-8 bundle must not load");
        assert!(
            matches!(err, LoadError::NoValidCorpus { .. }),
            "a non-UTF-8 bundle with no valid local must be NoValidCorpus, got {err:?}"
        );
    }

    /// A truncated (partial) bundle must not panic: it is rejected and, with no
    /// valid local, surfaces as `NoValidCorpus`.
    #[test]
    fn a_truncated_bundle_does_not_panic_and_falls_back() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        write_bytes(&bundle, br#"{"schema_version":1,"snap"#);

        let err =
            load_snapshot(&data_dir, Some(&bundle)).expect_err("a truncated bundle must not load");
        assert!(
            matches!(err, LoadError::NoValidCorpus { .. }),
            "a truncated bundle with no valid local must be NoValidCorpus, got {err:?}"
        );
    }

    // -- Acceptance criterion 1 (companion): the loader never mutates the local. --

    /// The loader only *reads*: a corrupt local that forces a fallback is never
    /// deleted or mutated, so the last valid corpus (whatever it is) is
    /// preserved.
    #[test]
    fn the_loader_never_deletes_or_mutates_the_local_snapshot() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");
        let local_path = corpus::published_snapshot_path(&data_dir);

        corrupt_local(&data_dir, b"corrupt local");
        write_bundle(&bundle, &valid_snapshot("rust-docs-bundle"));

        load_snapshot(&data_dir, Some(&bundle)).expect("falls back to the bundle");

        // The corrupt local file is still present and byte-for-byte unchanged:
        // the loader read it, it never deleted or rewrote it.
        assert!(
            local_path.exists(),
            "the loader must not delete the local snapshot"
        );
        assert_eq!(
            fs::read(&local_path).expect("the local file is still present"),
            b"corrupt local",
        );
    }

    // -- Acceptance criterion 2: the loaded snapshot is fixed for the lifetime. --

    /// **AC2a**: publishing a newer snapshot to the same data directory does not
    /// change the identities an already-returned `RuntimeSnapshot` reports — the
    /// snapshot is held fixed. A *fresh* load does pick up the newer snapshot,
    /// proving the selection reads the file while the held snapshot does not.
    #[test]
    fn a_later_publish_does_not_change_the_loaded_snapshot_identities() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");

        // Load a snapshot (v1) and hold it.
        publish_snapshot(&data_dir, &valid_snapshot("rust-docs-v1")).expect("publish v1");
        let loaded = load_snapshot(&data_dir, None).expect("load v1");
        let original_id = loaded.manifest.body.snapshot_id.as_str().to_string();
        let original_section_ids: Vec<String> = loaded
            .manifest
            .body
            .sections
            .iter()
            .map(|s| s.id.as_str().to_string())
            .collect();
        assert_eq!(original_id, "rust-docs-v1");

        // Publish a newer snapshot (v2) over the same data directory.
        publish_snapshot(&data_dir, &valid_snapshot("rust-docs-v2")).expect("publish v2 over v1");

        // The already-held snapshot is unchanged by the later publish: its
        // identities still match what was captured before the newer publish.
        assert_eq!(
            loaded.manifest.body.snapshot_id.as_str(),
            original_id.as_str(),
            "the held snapshot must keep its original snapshot id"
        );
        assert_eq!(
            loaded
                .manifest
                .body
                .sections
                .iter()
                .map(|s| s.id.as_str().to_string())
                .collect::<Vec<_>>(),
            original_section_ids,
            "the held snapshot must keep its original section ids"
        );

        // A fresh load *does* pick up the newer snapshot: the selection reads the
        // file, and it is the held snapshot (not the file) that stays fixed.
        let reloaded = load_snapshot(&data_dir, None).expect("reload v2");
        assert_eq!(
            reloaded.manifest.body.snapshot_id.as_str(),
            "rust-docs-v2",
            "a fresh load must read the newest published snapshot"
        );
    }

    /// **AC2b**: the selection is a pure function of its two paths — two
    /// independent loads of the same inputs return equal results, with no network
    /// call and no mutation (the loader is read-only).
    #[test]
    fn load_snapshot_is_deterministic_and_read_only() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");

        publish_snapshot(&data_dir, &valid_snapshot("rust-docs-v1")).expect("publish");

        let first = load_snapshot(&data_dir, None).expect("first load");
        let second = load_snapshot(&data_dir, None).expect("second load");

        assert_eq!(
            first.manifest, second.manifest,
            "the same inputs must yield the same manifest"
        );
        assert_eq!(
            first.source, second.source,
            "the same inputs must yield the same source"
        );
    }

    /// `LoadError::NoValidCorpus` reports the source that was *not* attempted as
    /// `None`, and its `Display` names both the reasons it did gather and the
    /// `sync` remedy.
    #[test]
    fn no_valid_corpus_reports_reasons_and_the_sync_remedy() {
        let err = LoadError::NoValidCorpus {
            local: Some("reading local published snapshot: <reason>".to_string()),
            bundle: None,
        };
        let message = err.to_string();
        assert!(
            message.contains("reading local published snapshot"),
            "the gathered local reason must appear: {message}"
        );
        assert!(
            message.contains("no bundled snapshot was provided"),
            "the unattempted bundle must be named: {message}"
        );
        assert!(
            message.to_lowercase().contains("sync"),
            "the remedy must name `sync`: {message}"
        );
    }

    /// `LoadError::Source` preserves its cause through
    /// [`std::error::Error::source`], so the full error chain survives.
    #[test]
    fn source_error_preserves_the_cause_chain() {
        use std::error::Error;

        let err = LoadError::source(
            "bundled snapshot",
            PublishError::io(
                "reading bundled snapshot",
                std::io::Error::new(std::io::ErrorKind::NotFound, "gone"),
            ),
        );
        assert!(
            err.to_string().contains("bundled snapshot"),
            "the context must appear: {err}"
        );
        let source = err.source().expect("a Source error must carry its cause");
        assert!(
            source.to_string().contains("reading bundled snapshot"),
            "the underlying PublishError must surface through source(): {source}"
        );
    }

    // -- The embedded, binary-shipped bundle: the first-sync fallback (§5). --

    /// **AC1 (issue #31)**: a fresh install with **no** local snapshot serves
    /// the validated snapshot embedded in the binary — no network, no `sync`
    /// required. This is the offline-first-launch guarantee `plan.md` §5 /
    /// `docs/LICENSING.md` §5 calls for.
    #[test]
    fn an_embedded_snapshot_makes_a_fresh_install_work_offline() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        // No local snapshot exists; the embedded bundle is the fallback.
        let rt = load_snapshot_embedded(&data_dir, crate::bundled::JSON.as_bytes())
            .expect("the bundled snapshot must load offline");

        assert!(
            matches!(rt.source, SnapshotSource::Embedded),
            "with no local snapshot, the embedded bundle must be selected"
        );
        assert_eq!(
            rt.manifest.body.snapshot_id.as_str(),
            crate::bundled::SNAPSHOT_ID,
            "the served snapshot must be the embedded seed"
        );
    }

    /// A valid local snapshot (from a prior `sync`) is **preferred** over the
    /// embedded bundle: the seed is a fallback, not the steady state.
    #[test]
    fn a_local_snapshot_is_preferred_over_the_embedded_bundle() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        publish_snapshot(&data_dir, &valid_snapshot("rust-docs-local"))
            .expect("the local snapshot must publish");

        let rt = load_snapshot_embedded(&data_dir, crate::bundled::JSON.as_bytes())
            .expect("a valid local must load");

        assert!(
            matches!(rt.source, SnapshotSource::Local { .. }),
            "a valid local snapshot must be preferred over the embedded bundle"
        );
        assert_eq!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-local");
        assert_ne!(
            rt.manifest.body.snapshot_id.as_str(),
            crate::bundled::SNAPSHOT_ID,
            "the embedded seed must not be consulted when a local snapshot is valid"
        );
    }

    /// A corrupt embedded blob (the real bundle is always valid, but the shared
    /// gate must still reject one) yields an actionable, `sync`-directing error
    /// rather than a panic — the loader never starts an apparently-healthy
    /// empty server.
    #[test]
    fn a_corrupt_embedded_blob_fails_actionably() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");

        let err = load_snapshot_embedded(&data_dir, b"this is not a snapshot")
            .expect_err("a corrupt blob must fail");
        let message = err.to_string();
        assert!(
            message.to_lowercase().contains("sync"),
            "the remedy must name `sync`: {message}"
        );
    }

    /// The embedded bundle carries every one of the eight required sources and
    /// their attribution, and validates as a complete corpus — the seed is a
    /// real, usable corpus, not a placeholder.
    #[test]
    fn the_embedded_bundle_covers_all_eight_sources_and_their_attribution() {
        let parsed = SnapshotManifest::from_json_str(crate::bundled::JSON)
            .expect("the embedded JSON parses");

        for collection in SourceCollection::ALL {
            let id = collection.id();
            assert!(
                parsed.body.sources.iter().any(|s| s.id.as_str() == id),
                "the embedded bundle must include the {id} source"
            );
            assert!(
                parsed
                    .body
                    .attribution
                    .iter()
                    .any(|a| a.source.as_str() == id),
                "the embedded bundle must attribute the {id} source"
            );
        }
        assert_eq!(
            parsed.body.attribution.len(),
            SourceCollection::ALL.len(),
            "every source must carry exactly one attribution record"
        );
        assert!(
            crate::corpus::validate_snapshot(&parsed).is_valid(),
            "the embedded bundle must be a complete, valid corpus"
        );
    }

    /// Selecting the embedded snapshot is read-only: a corrupt local is never
    /// deleted or mutated (the last valid corpus is always preserved).
    #[test]
    fn an_embedded_load_never_touches_the_local_corpus() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let local_path = corpus::published_snapshot_path(&data_dir);
        corrupt_local(&data_dir, b"corrupt local");

        let rt = load_snapshot_embedded(&data_dir, crate::bundled::JSON.as_bytes())
            .expect("the embedded bundle must load over a corrupt local");
        assert!(
            matches!(rt.source, SnapshotSource::Embedded),
            "a corrupt local must fall back to the embedded bundle"
        );
        assert_eq!(
            fs::read(&local_path).expect("the local file is still present"),
            b"corrupt local",
            "the loader must not delete or rewrite the local snapshot"
        );
    }

    // -- Issue #151: the selection completeness gate. --

    /// **AC4**: an incomplete local snapshot (well-formed but missing required
    /// collections) must **not** be selected over a valid, complete bundle. The
    /// #151 bug let a one-collection local silently replace the valid 8-source
    /// corpus; the gate now falls through to the bundle instead.
    #[test]
    fn an_incomplete_local_falls_back_to_a_valid_bundle() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");

        // An incomplete local: well-formed (so `publish_snapshot` accepts it),
        // but only one collection of content.
        publish_snapshot(&data_dir, &incomplete_snapshot("rust-docs-partial"))
            .expect("an incomplete-but-well-formed local can be published");
        // A valid, complete bundle.
        write_bundle(&bundle, &valid_snapshot("rust-docs-bundle"));

        let rt = load_snapshot(&data_dir, Some(&bundle))
            .expect("the complete bundle must be selected over an incomplete local");

        // The incomplete local must NOT be selected; the valid bundle is.
        assert_eq!(
            rt.source,
            SnapshotSource::Bundle { path: bundle },
            "an incomplete local must not be preferred over a valid bundle"
        );
        assert_eq!(rt.manifest.body.snapshot_id.as_str(), "rust-docs-bundle");
    }

    /// An incomplete local with no valid bundle yields an actionable
    /// `NoValidCorpus` error rather than serving a degraded corpus — a fresh
    /// install must never start an apparently-healthy but incomplete server.
    #[test]
    fn an_incomplete_local_with_no_bundle_is_no_valid_corpus() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        publish_snapshot(&data_dir, &incomplete_snapshot("rust-docs-partial"))
            .expect("the incomplete local can be published");

        let err = load_snapshot(&data_dir, None)
            .expect_err("an incomplete local with no bundle must fail");
        assert!(
            matches!(err, LoadError::NoValidCorpus { .. }),
            "an incomplete local with no bundle must yield NoValidCorpus, got {err:?}"
        );
        // The error explains the incompleteness, directing the operator to sync.
        let message = err.to_string();
        assert!(
            message.contains("incomplete") || message.contains("gap"),
            "the NoValidCorpus error must name the incompleteness: {message}"
        );
    }

    /// The selection reads the incomplete local but never deletes or rewrites
    /// it: the last published file stays byte-for-byte intact.
    #[test]
    fn an_incomplete_local_is_never_deleted_by_the_selection() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        let bundle = tmp.0.join("bundle.json");
        let local_path = corpus::published_snapshot_path(&data_dir);

        publish_snapshot(&data_dir, &incomplete_snapshot("rust-docs-partial"))
            .expect("the incomplete local can be published");
        let original = fs::read(&local_path).expect("the local file is present");
        write_bundle(&bundle, &valid_snapshot("rust-docs-bundle"));

        // The selection falls back to the bundle but must not touch the local.
        load_snapshot(&data_dir, Some(&bundle)).expect("the bundle must be selected");
        assert_eq!(
            fs::read(&local_path).expect("the local file is still present"),
            original,
            "the selection must not delete or rewrite the incomplete local"
        );
    }

    /// **AC4** (embedded path): an incomplete local falls back to the shipped
    /// embedded bundle, which is a complete production corpus.
    #[test]
    fn an_incomplete_local_falls_back_to_the_embedded_bundle() {
        let tmp = temp_dir();
        let data_dir = tmp.0.join("data");
        publish_snapshot(&data_dir, &incomplete_snapshot("rust-docs-partial"))
            .expect("the incomplete local can be published");

        let rt = load_snapshot_embedded(&data_dir, crate::bundled::JSON.as_bytes())
            .expect("the complete embedded bundle must be selected over an incomplete local");

        assert!(
            matches!(rt.source, SnapshotSource::Embedded),
            "an incomplete local must not be preferred over the embedded bundle"
        );
        assert_eq!(
            rt.manifest.body.snapshot_id.as_str(),
            crate::bundled::SNAPSHOT_ID,
            "the served snapshot must be the embedded seed"
        );
    }
}
