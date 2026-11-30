use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::Digest;
use thiserror::Error;

use crate::domain::{
    ContentHash, Document, DocumentId, DocumentSegmentation, DocumentSource, Location, MediaType,
    NormalizedDocumentHash, ParagraphContentClass, ParagraphSectionCoverage, ParagraphTextUnitSet,
    SectionId, SentenceParagraphCoverage, SentenceTextUnit, SentenceTextUnitSet,
    TEXT_SEGMENTATION_VERSION, TextLocator, TextUnit,
};

use super::get_text_units::{
    EffectiveTextUnitKind, RequestedTextUnitKind, TextUnitCoveragePolicy, TextUnitDirection,
    TextUnitEnumerationCoverage,
};
use super::open_document::OpenDocumentResult;
use super::reading_profile::ReliabilitySummary;
use super::section_rows;
use super::text_unit_stream::{SectionStreamPlan, StreamUnit, plan_section_stream};

/// The ingest fingerprint a SQLite `text_unit_documents_v2` row carries while its document's
/// section rows are being replaced in chunks. The row (and every section row under its `doc_key`)
/// must answer "not ingested" to any read until the final chunk commit flips the fingerprint to
/// the real one, so a crash in the middle of the write can never leave a document that reads as
/// complete but is partial. It is part of the store contract because the v2 readers resolve it.
pub const INGEST_IN_PROGRESS_FINGERPRINT: &str = "chunked-ingest/in-progress";

/// The tokenizer's version. It is named in every search result and in the open-result key
/// (`tokenizer_version`), so a bump makes every stored open result a miss once; it never
/// re-extracts, re-ingests or renumbers a handle.
///
/// v1 -> v2 is the deploy-time bump for the D3 search work: #319 (`sr2`) folds a Traditional
/// character and its Simplified spelling to one token (the Han fold), and #327 (`sr3`) width-folds
/// fullwidth Latin and digits and compacts whitespace and punctuation so a phrase matches across
/// spaces, width and quote style.
pub const LEXICAL_TOKENIZER_VERSION: &str = "lexical-tokenizer/v2";
pub const LEGACY_SEARCH_TOKENIZER_VERSION: &str = "legacy-search-tokenizer/unversioned";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetrievalOptions {
    pub auth_profile: Option<String>,
    pub force_refresh: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetrievedResource {
    pub source: DocumentSource,
    pub final_source: DocumentSource,
    pub media_type: MediaType,
    pub bytes: Vec<u8>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

/// The document identity row behind a v2 handle's `doc_key`, plus the ingest fingerprint stored
/// beside it. Reading this row is the same lookup the handle needed anyway; the fingerprint lets a
/// reader notice a parser deploy without adding a hot-path query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentKeyRow {
    pub document_id: DocumentId,
    pub ingest_fingerprint: Option<String>,
}

/// The unit a handle remap names. Document and section structure handles are units of the tree;
/// paragraph and sentence handles are text units.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HandleRemapUnit {
    Document,
    Section {
        section_key: i64,
    },
    Paragraph {
        section_key: i64,
        paragraph_index: usize,
    },
    Sentence {
        section_key: i64,
        paragraph_index: usize,
        sentence_index: usize,
    },
}

/// One stored remap step. The target checksum is the document identity checksum under which
/// `target` was minted; a reader follows another step when that identity has itself been replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandleRemap {
    pub target_checksum: String,
    pub target: HandleRemapUnit,
}

#[async_trait]
pub trait OcrEvidenceStore: Send + Sync {
    async fn put_immutable(&self, identity: &str, bytes: &[u8])
    -> Result<String, ApplicationError>;
    async fn get(&self, digest: &str) -> Result<Option<Vec<u8>>, ApplicationError>;
}

/// The encoded image format `source_view` may emit. `Auto` keeps text/vector
/// pages as PNG and sends raster-dominated pages as JPEG; `Png` is the
/// compatibility mode whose bytes are the historical PNG output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SourceViewOutputFormat {
    #[default]
    Auto,
    Png,
}

impl SourceViewOutputFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Png => "png",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "png" => Some(Self::Png),
            _ => None,
        }
    }
}

/// JPEG quality for raster-dominated pages in `auto` mode. It is deliberately
/// constant, not an operator knob: the value is part of the render cache key.
pub const SOURCE_VIEW_JPEG_QUALITY: u8 = 85;
/// Version of the deterministic raster-page rule used in `auto` mode.
pub const SOURCE_VIEW_RASTER_RULE_VERSION: &str = "raster-coverage-50-bbox/v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceViewRenderOptions {
    pub dpi: u32,
    pub max_pages: usize,
    pub max_width: u32,
    pub max_height: u32,
    pub max_pixels: u64,
    pub max_image_bytes: usize,
    pub max_decoded_stream_bytes: u64,
    pub format: SourceViewOutputFormat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedSourceView {
    pub media_type: MediaType,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub page_count: usize,
}

/// File metadata the rendered-page cache uses to notice that a mapped source
/// file no longer is the file a cache entry was rendered from. This is not a
/// replacement for the worker's sha256 check on a miss; it is the cheap
/// freshness check that lets a hit avoid reading a large PDF again.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceViewCacheFileFingerprint {
    pub len: u64,
    pub modified_ns: u64,
    pub changed_ns: Option<i64>,
    pub device: Option<u64>,
    pub inode: Option<u64>,
}

/// Synchronous rendered-page cache port. Calls happen inside the same blocking
/// task as rendering; implementations must make every entry write atomic.
pub trait RenderedSourceViewCache: Send + Sync {
    /// Freshness evidence for a mapped source file. Implementations may use
    /// filesystem metadata; the renderer's sha256 check remains authoritative
    /// on every cache miss.
    fn fingerprint(
        &self,
        path: &std::path::Path,
    ) -> Result<SourceViewCacheFileFingerprint, ApplicationError>;

    /// Returns the first usable entry among `keys`. `fingerprint`, when given,
    /// must match the fingerprint stored with the entry.
    fn get(
        &self,
        keys: &[String],
        fingerprint: Option<&SourceViewCacheFileFingerprint>,
    ) -> Result<Option<RenderedSourceView>, ApplicationError>;

    fn put(
        &self,
        key: &str,
        view: &RenderedSourceView,
        fingerprint: Option<SourceViewCacheFileFingerprint>,
    ) -> Result<(), ApplicationError>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub section_id: SectionId,
    pub title: String,
    pub source: DocumentSource,
    pub snippet: String,
    pub score: f32,
    pub location: Location,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchHitKind {
    Section,
    Paragraph,
    Sentence,
}

impl SearchHitKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Section => "section",
            Self::Paragraph => "paragraph",
            Self::Sentence => "sentence",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LexicalSearchHit {
    pub section_id: SectionId,
    pub title: String,
    pub source: DocumentSource,
    pub snippet: String,
    pub score: f32,
    pub location: Location,
    pub candidate_kind: SearchHitKind,
    pub text_locator: TextLocator,
    pub tokenizer_version: String,
}

/// The hits of one lexical search plus the count of matching units.
///
/// `hits` holds at most the requested `limit` hits, ordered for a reader: the best hit per section
/// first, then the second hits, so a page covers up to `limit` sections instead of one section's
/// whole match list. `total` counts every unit the query matches — a sentence, a paragraph no
/// sentence of which matched, or a section title — whether or not it made the page, so a caller can
/// tell a word occurring twice from one occurring a thousand times. It counts exactly the hits a
/// caller could page through: a paragraph copy its matching sentence already answers is not one.
#[derive(Clone, Debug, PartialEq)]
pub struct LexicalScanResult {
    pub hits: Vec<LexicalSearchHit>,
    pub total: usize,
    /// Whether the strict all-token pass matched nothing and these hits are the relaxed any-token
    /// ranking: some query tokens never matched. The fallback is all-or-nothing, so one flag
    /// describes the whole result.
    pub relaxed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParsedCacheKey {
    pub final_source: DocumentSource,
    pub raw_sha256: String,
    pub normalization_version: String,
    pub ocr_fingerprint: String,
}

/// The evidence behind an `ocr_required` answer: the page count and how many
/// characters the backend could extract. `None` fields mean the caller did not
/// measure them (the layout backend's worker path), and the message then stays
/// generic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct OcrRequiredDetail {
    pub pages: Option<usize>,
    pub characters: Option<usize>,
}

impl OcrRequiredDetail {
    pub const fn measured(pages: usize, characters: usize) -> Self {
        Self {
            pages: Some(pages),
            characters: Some(characters),
        }
    }

    pub const fn unmeasured() -> Self {
        Self {
            pages: None,
            characters: None,
        }
    }
}

impl std::fmt::Display for OcrRequiredDetail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.pages, self.characters) {
            (Some(pages), Some(characters)) => write!(
                formatter,
                "this PDF has no text layer ({pages} page{}, {characters} character{}); it needs OCR",
                if pages == 1 { "" } else { "s" },
                if characters == 1 { "" } else { "s" },
            ),
            // The layout backend's worker path measures neither count, and its
            // failure is a text layer it cannot read rather than a missing one,
            // so it keeps the message it had before PDF-4a.
            _ => formatter.write_str(
                "source contains image-only pages requiring inspection; enable local OCR or provide a usable text layer",
            ),
        }
    }
}

/// The source-view render limit a page hit. The workers report it as data, so
/// the parent never matches on message text to tell a limit rejection from a
/// crash or an invalid PDF.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SourceViewLimitKind {
    /// A decoded PDF stream exceeded `max_decoded_stream_bytes`.
    DecodedStreamBytes,
    /// An embedded image's pixel count exceeded `max_pixels`.
    EmbeddedImagePixels,
    /// A page dimension exceeded `max_width`, `max_height` or the renderer's
    /// own dimension cap.
    PageDimensions,
    /// The rendered pixel count exceeded `max_pixels`.
    RenderedPixels,
    /// The encoded page image exceeded `max_image_bytes`.
    ImageBytes,
    /// The document's page count exceeded `max_pages`.
    PageCount,
    /// The document's object count exceeded the parser's object cap.
    DocumentObjects,
    /// The renderer exceeded the worker wall-clock timeout. `measured` and
    /// `limit` are milliseconds.
    Timeout,
}

/// The evidence behind a source-view `too_large` answer: the page that could
/// not be rendered, which limit it hit, and the measured value vs. the
/// configured limit when the renderer knows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceViewLimitDetail {
    /// The 1-based page the render was asked for.
    pub page: u32,
    pub kind: SourceViewLimitKind,
    pub measured: Option<u64>,
    pub limit: Option<u64>,
}

impl SourceViewLimitDetail {
    pub const fn new(
        page: u32,
        kind: SourceViewLimitKind,
        measured: Option<u64>,
        limit: Option<u64>,
    ) -> Self {
        Self {
            page,
            kind,
            measured,
            limit,
        }
    }
}

impl std::fmt::Display for SourceViewLimitDetail {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let base = match self.kind {
            SourceViewLimitKind::DecodedStreamBytes => {
                "decoded PDF stream exceeds configured limit"
            }
            SourceViewLimitKind::EmbeddedImagePixels => "embedded image exceeds pixel limit",
            SourceViewLimitKind::PageDimensions => {
                "source-view dimensions exceed configured limits"
            }
            SourceViewLimitKind::RenderedPixels => "rendered dimensions exceed configured limits",
            SourceViewLimitKind::ImageBytes => "source-view image exceeds byte limit",
            SourceViewLimitKind::PageCount => "PDF page count exceeds configured limit",
            SourceViewLimitKind::DocumentObjects => "PDF object count exceeds configured limit",
            SourceViewLimitKind::Timeout => "source-view render exceeded configured timeout",
        };
        match (self.measured, self.limit) {
            (Some(measured), Some(limit)) => write!(formatter, "{base} ({measured} > {limit})"),
            _ => formatter.write_str(base),
        }
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ApplicationError {
    #[error("source blocked: {0}")]
    BlockedSource(String),
    #[error("retrieval failed: {0}")]
    RetrievalFailed(String),
    #[error("parse failed: {0}")]
    ParseFailed(String),
    #[error("unsupported text encoding: {0}")]
    UnsupportedTextEncoding(String),
    #[error("local OCR worker failed; no parsed document was published")]
    OcrFailed,
    #[error("local OCR dependencies are unavailable or changed; operator repair is required")]
    OcrUnavailable,
    #[error("{0}")]
    OcrRequired(OcrRequiredDetail),
    #[error("local OCR found no supported prose projection; inspect the original source")]
    OcrNoSupportedProjection,
    #[error("local OCR is busy; retry explicitly later")]
    OcrBusy,
    #[error("local OCR exceeded its shared time budget; retry explicitly later")]
    OcrTimeout,
    #[error("local OCR input or output exceeds the configured resource limit")]
    OcrResourceLimit,
    #[error("resource limit exceeded: {0}")]
    ResourceLimitExceeded(String),
    #[error("authentication profile failed: {0}")]
    AuthenticationFailed(String),
    #[error("document repository failed: {0}")]
    RepositoryFailed(String),
    #[error("cache failed: {0}")]
    CacheFailed(String),
    #[error("search index failed: {0}")]
    IndexFailed(String),
    #[error("text unit index failed: {0}")]
    TextUnitIndexFailed(String),
    #[error("document not found")]
    DocumentNotFound,
    #[error("section not found")]
    SectionNotFound,
    #[error("invalid source locator: {0}")]
    InvalidLocator(String),
    #[error("stale source locator: {0}")]
    StaleLocator(String),
    #[error("stale structure resolution: {0}")]
    StaleStructure(String),
    #[error("stale persisted document: {0}")]
    StaleDocument(String),
    #[error("invalid read cursor: {0}")]
    InvalidCursor(String),
    #[error("stale read cursor: {0}")]
    StaleCursor(String),
    #[error("read cursor target mismatch: {0}")]
    CursorTargetMismatch(String),
    #[error("read cursor encoding failed: {0}")]
    CursorEncodingFailed(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("source view failed: {0}")]
    SourceViewFailed(String),
    #[error("{0}")]
    SourceViewLimitExceeded(SourceViewLimitDetail),
}

#[async_trait]
pub trait SourcePolicy: Send + Sync {
    async fn validate(&self, source: &DocumentSource) -> Result<(), ApplicationError>;
}

#[async_trait]
pub trait Retriever: Send + Sync {
    async fn retrieve(
        &self,
        source: &DocumentSource,
        options: &RetrievalOptions,
    ) -> Result<RetrievedResource, ApplicationError>;
}

#[async_trait]
pub trait Parser: Send + Sync {
    async fn parse(&self, resource: RetrievedResource) -> Result<Document, ApplicationError>;

    /// Parses `resource` and returns the text segmentation the parser had to build anyway, so a
    /// caller that needs the segmentation never builds the same one twice. The default parses
    /// without a segmentation, and every parser whose parse path has no segmentation returns
    /// `None`; the caller then segments the returned document itself.
    async fn parse_with_segmentation(
        &self,
        resource: RetrievedResource,
    ) -> Result<(Document, Option<Arc<DocumentSegmentation>>), ApplicationError> {
        Ok((self.parse(resource).await?, None))
    }
}

pub trait SourceViewRenderer: Send + Sync {
    /// The stable cache namespace of the concrete rendering engine and its
    /// pinned versions. Renderers whose output bytes are interchangeable may
    /// share one namespace; process isolation alone is not an output input.
    fn cache_namespace(&self) -> &'static str {
        "source-view-renderer/unversioned"
    }

    fn render(
        &self,
        bytes: Vec<u8>,
        media_type: MediaType,
        page: u32,
        options: SourceViewRenderOptions,
    ) -> Result<RenderedSourceView, ApplicationError>;

    /// Renders `path`, a local file the renderer reads itself instead of being
    /// handed staged bytes. `expected_source_sha256` is the document's stored
    /// `content_hash`: the renderer must verify the bytes it renders against it
    /// and answer `StaleLocator` on a mismatch — never a render of other bytes.
    /// The default reads the file and delegates to [`Self::render`]; renderers
    /// with an out-of-process worker hand the path to the worker instead.
    fn render_local_file(
        &self,
        path: &std::path::Path,
        expected_source_sha256: &str,
        media_type: MediaType,
        page: u32,
        options: SourceViewRenderOptions,
    ) -> Result<RenderedSourceView, ApplicationError> {
        let bytes = std::fs::read(path).map_err(|error| {
            ApplicationError::SourceViewFailed(format!(
                "failed to read local source-view file {}: {error}",
                path.display()
            ))
        })?;
        let actual = format!(
            "sha256:{}",
            crate::hex::hex_lower(sha2::Sha256::digest(&bytes))
        );
        if actual != expected_source_sha256 {
            return Err(ApplicationError::StaleLocator(format!(
                "raw content hash changed from {expected_source_sha256} to {actual}"
            )));
        }
        self.render(bytes, media_type, page, options)
    }
}

/// A document source resolved to a file a source-view worker reads itself:
/// the canonical path a local file resolves to under the local-file policy,
/// or the body file of a URL source's raw-cache entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLocalSource {
    /// The file path handed to the worker.
    pub path: std::path::PathBuf,
    /// The `final_source` the resolution reports — `file://{path}` for a local
    /// file, the stored `final_source` of a raw-cache entry.
    pub final_source: DocumentSource,
    /// The media type the same resolution reports.
    pub media_type: MediaType,
}

/// Resolves a local-file `DocumentSource` to the canonical on-disk path a
/// source-view worker reads, under the same policy the retrieval chain
/// enforces — allowed roots, symlink canonicalization, and the document size
/// limit — without reading the file.
#[async_trait]
pub trait LocalSourceAccess: Send + Sync {
    async fn resolve(
        &self,
        source: &DocumentSource,
    ) -> Result<ResolvedLocalSource, ApplicationError>;
}

pub trait DocumentReliabilityInspector: Send + Sync {
    fn inspect(&self, document: &Document) -> Result<ReliabilitySummary, ApplicationError>;

    /// Inspects `document` reusing the segmentation the caller already built from it. The default
    /// ignores it.
    fn inspect_with_segmentation(
        &self,
        document: &Document,
        _segmentation: &DocumentSegmentation,
    ) -> Result<ReliabilitySummary, ApplicationError> {
        self.inspect(document)
    }
}

/// The key the retrieval chain scopes a document source to before it reads or
/// writes a raw-cache entry: the source itself for an unauthenticated request,
/// or the source namespaced by its auth profile so profiles never share
/// entries. The cache hashes this key into its file names; share the function,
/// never re-derive the key.
pub fn scoped_cache_key(source: &DocumentSource, auth_profile: Option<&str>) -> DocumentSource {
    match auth_profile {
        Some(profile) => DocumentSource(format!("auth-profile:{profile}\0{}", source.0)),
        None => source.clone(),
    }
}

/// A raw-cache entry located without reading its body: the body file a caller
/// may open or map itself, plus the stored metadata fields that decide whether
/// the entry may stand in for a fresh retrieval — its `final_source`, its
/// media type, and the body's length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocatedRawResource {
    /// The cache's own body file.
    pub body_path: std::path::PathBuf,
    /// The `final_source` stored in the entry's metadata.
    pub final_source: DocumentSource,
    /// The media type stored in the entry's metadata.
    pub media_type: MediaType,
    /// The body file's length in bytes.
    pub body_len: u64,
}

#[async_trait]
pub trait RawResourceCache: Send + Sync {
    async fn get(
        &self,
        source: &DocumentSource,
    ) -> Result<Option<RetrievedResource>, ApplicationError>;

    async fn put(
        &self,
        source: &DocumentSource,
        resource: RetrievedResource,
    ) -> Result<(), ApplicationError>;

    /// The entry stored under `source` — an already scoped cache key —
    /// located by reading only its metadata and statting its body, never the
    /// body bytes. `Ok(None)` covers everything short of a clean locate: no
    /// entry, unreadable or corrupt metadata, a missing body — the caller's
    /// fallback then reads through `get`, which reports the same state the
    /// retrieval path reports today. The default answers `None`: a cache
    /// without a body file, an in-memory cache, locates nothing.
    async fn locate(
        &self,
        source: &DocumentSource,
    ) -> Result<Option<LocatedRawResource>, ApplicationError> {
        let _ = source;
        Ok(None)
    }
}

/// The `max_document_bytes` refusal `BudgetedRetriever` applies to a retrieved
/// body and the source-view raw-cache path applies to a stat'ed one: the same
/// check and the same message, so a body over the limit fails identically
/// whether it was downloaded or only located.
pub fn check_document_size_limit(
    body_len: u64,
    max_document_bytes: usize,
) -> Result<(), ApplicationError> {
    if body_len > max_document_bytes as u64 {
        return Err(ApplicationError::ResourceLimitExceeded(format!(
            "document is {body_len} bytes; limit is {max_document_bytes} bytes"
        )));
    }
    Ok(())
}

/// The URL-level HTTP access check — `HttpAccessPolicy::parse_and_validate`'s
/// scheme, credential and host rules — without DNS or any network I/O. The
/// source-view raw-cache path applies it before a stored body may stand in for
/// the origin; every `HttpAccessPolicy` implements it (see `security::http`).
pub trait HttpUrlPolicy: Send + Sync {
    fn check_url(&self, source: &DocumentSource) -> Result<(), ApplicationError>;
}

#[async_trait]
pub trait ParsedDocumentCache: Send + Sync {
    async fn get(&self, key: &ParsedCacheKey) -> Result<Option<Document>, ApplicationError>;

    async fn put(&self, key: ParsedCacheKey, document: Document) -> Result<(), ApplicationError>;
}

/// Stores the result of opening a document, keyed by its id and an open-result fingerprint.
#[async_trait]
pub trait OpenResultStore: Send + Sync {
    /// The stored result for `id`, only if it was stored under exactly `fingerprint`.
    /// A row that no longer deserializes is a miss (Ok(None)), not an error.
    async fn get(
        &self,
        id: &DocumentId,
        fingerprint: &str,
    ) -> Result<Option<OpenDocumentResult>, ApplicationError>;

    async fn put(
        &self,
        result: &OpenDocumentResult,
        fingerprint: &str,
    ) -> Result<(), ApplicationError>;

    async fn remove(&self, id: &DocumentId) -> Result<(), ApplicationError>;
}

/// The fields of one stored document that a reader needs before it looks at any section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentHeader {
    pub id: DocumentId,
    pub source: DocumentSource,
    pub title: String,
    pub media_type: MediaType,
    pub content_hash: ContentHash,
    pub normalized_document_hash: Option<NormalizedDocumentHash>,
    pub section_count: usize,
    pub root_count: usize,
}

/// One section of the stored tree, without its text.
///
/// `section_key` is the section's index in depth-first document order, the numbering
/// `section_layout_v2.section_key` uses, and `subtree_end_key` is the last key inside its subtree,
/// so a subtree is the contiguous range `[section_key, subtree_end_key]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionRow {
    pub section_key: i64,
    pub id: SectionId,
    /// `None` for a root section.
    pub parent_key: Option<i64>,
    pub level: u8,
    pub title: String,
    pub location: Location,
    pub subtree_end_key: i64,
}

/// The body-order neighbourhood of one section: its position, the length of the whole order and
/// the `(ord, section_key)` pairs around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyOrderWindow {
    pub ord: usize,
    pub len: usize,
    /// Ascending `ord`, always including the section itself.
    pub window: Vec<(usize, i64)>,
}

/// The original-source page lookup of one normalized text range. `NoBindings`
/// means the document has no binding rows at all, so legacy single-page section
/// evidence may still apply; `NoCoveringBinding` means rows exist but none
/// contains the range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginalSourceRangePage {
    NoBindings,
    NoCoveringBinding,
    Page(u32),
    Ambiguous,
}

#[async_trait]
pub trait DocumentRepository: Send + Sync {
    async fn save(&self, document: Document) -> Result<(), ApplicationError>;

    /// Saves a document the caller keeps using, without copying it when the repository can share it.
    async fn save_shared(&self, document: Arc<Document>) -> Result<(), ApplicationError> {
        self.save(Arc::unwrap_or_clone(document)).await
    }

    async fn get(&self, id: &DocumentId) -> Result<Option<Arc<Document>>, ApplicationError>;

    /// The document and its normalized document hash. The default computes the hash (O(document));
    /// stores override it to return a hash saved when the document was stored.
    async fn get_with_hash(
        &self,
        id: &DocumentId,
    ) -> Result<Option<(Arc<Document>, NormalizedDocumentHash)>, ApplicationError> {
        Ok(self.get(id).await?.map(|document| {
            let hash = document.normalized_document_hash();
            (document, hash)
        }))
    }

    /// The document with no section text and only its light metadata entries, plus its normalized
    /// document hash: what a reader that needs the section tree and nothing else pays for a read.
    /// The default loads the full document, which is correct but not light.
    async fn get_light_with_hash(
        &self,
        id: &DocumentId,
    ) -> Result<Option<(Arc<Document>, NormalizedDocumentHash)>, ApplicationError> {
        self.get_with_hash(id).await
    }

    /// The full document rebuilt from the stored section rows, plus its normalized document hash:
    /// the one call a path that needs a whole `Document` uses now that `document_json` no longer
    /// carries the tree. `with_text` asks for every section's `content`; a caller that renders or
    /// walks the tree but reads section text elsewhere passes `false`.
    ///
    /// The default asks the store for the full document when text is wanted and for the light
    /// document otherwise, so a store that overrides only one of them answers correctly.
    async fn get_rebuilt_with_hash(
        &self,
        id: &DocumentId,
        with_text: bool,
    ) -> Result<Option<(Arc<Document>, NormalizedDocumentHash)>, ApplicationError> {
        if with_text {
            self.get_with_hash(id).await
        } else {
            self.get_light_with_hash(id).await
        }
    }

    /// One metadata entry of the document. The default loads the whole document.
    async fn load_metadata(
        &self,
        id: &DocumentId,
        key: &str,
    ) -> Result<Option<String>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .and_then(|(document, _)| document.metadata.get(key).cloned()))
    }

    /// The stored text of exactly one section, not its subtree. The default loads the whole
    /// document and reads that section's text from it.
    async fn load_section_text(
        &self,
        id: &DocumentId,
        section_id: &SectionId,
    ) -> Result<Option<String>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .and_then(|(document, _)| document.find_section(section_id).map(|s| s.content.clone())))
    }

    /// The number of Unicode scalars of exactly one section's normalized text, i.e.
    /// `Section::normalized_text_len()`, without reading the text. The default reads the section's
    /// text and counts it; a store that keeps the length next to the text overrides this with one
    /// row read.
    async fn load_section_char_len(
        &self,
        id: &DocumentId,
        section_id: &SectionId,
    ) -> Result<Option<usize>, ApplicationError> {
        Ok(self
            .load_section_text(id, section_id)
            .await?
            .map(|text| text.chars().count()))
    }

    /// The original-source page the normalized offset `offset` of `section_id` binds to: the
    /// stored binding whose range contains the offset (`start <= offset < end`). `Ok(None)` when
    /// no stored binding covers it — the section has no binding rows, or the offset falls between
    /// them. The default loads the whole document and scans its persisted binding map; a store
    /// that keeps the bindings as indexed rows overrides it with one row read.
    async fn original_source_page_at(
        &self,
        id: &DocumentId,
        section_id: &SectionId,
        offset: usize,
    ) -> Result<Option<u32>, ApplicationError> {
        let Some((document, _)) = self.get_with_hash(id).await? else {
            return Ok(None);
        };
        let Some(map) = document
            .original_source_binding_map()
            .map_err(|error| ApplicationError::RepositoryFailed(error.to_string()))?
        else {
            return Ok(None);
        };
        Ok(map.page_at_offset(section_id, offset))
    }

    /// The page binding containing a whole normalized range, with the same
    /// overlap/ambiguity decision as `OriginalSourceBindingMap::target_for_range`.
    /// The default loads the document map; stores with indexed binding rows
    /// answer with point queries.
    async fn original_source_page_for_range(
        &self,
        id: &DocumentId,
        section_id: &SectionId,
        range: crate::domain::NormalizedTextRange,
    ) -> Result<OriginalSourceRangePage, ApplicationError> {
        let Some((document, _)) = self.get_with_hash(id).await? else {
            return Ok(OriginalSourceRangePage::NoBindings);
        };
        let Some(map) = document
            .original_source_binding_map()
            .map_err(|error| ApplicationError::RepositoryFailed(error.to_string()))?
        else {
            return Ok(OriginalSourceRangePage::NoBindings);
        };
        match map.target_for_range(section_id, range) {
            Ok(Some(crate::domain::OriginalSourceTarget::Page { page_number })) => {
                Ok(OriginalSourceRangePage::Page(page_number))
            }
            Ok(None) => Ok(OriginalSourceRangePage::NoCoveringBinding),
            Err(crate::domain::OriginalSourceBindingError::AmbiguousTarget) => {
                Ok(OriginalSourceRangePage::Ambiguous)
            }
            Err(error) => Err(ApplicationError::RepositoryFailed(error.to_string())),
        }
    }

    /// True when this document predates the original-source binding rows in a way a reopen
    /// fixes: it keeps no `original_source_bindings_v1` rows at all and its stored open result
    /// is absent or not of the current `TEXT_UNIT_STORE_VERSION`. A document with any rows, or
    /// one ingested under the current version, reports false — reopening it cannot add rows.
    /// The default answers false, so a store that cannot see the open-result version falls back
    /// to the section's own page or to no page rather than to a `stale_handle` a reopen would
    /// not fix.
    async fn original_source_bindings_stale(
        &self,
        id: &DocumentId,
    ) -> Result<bool, ApplicationError> {
        let _ = id;
        Ok(false)
    }

    /// The document's canonical body order as `section_body_order` computes it: the section ids in
    /// body order, or the exact error that function returns for this document. `Ok(None)` when this
    /// repository holds no body order for `id`.
    ///
    /// The default loads the whole document and computes the order, which is correct but costs the
    /// EPUB structure map parse; a store that keeps the computed result overrides this.
    async fn body_order(
        &self,
        id: &DocumentId,
    ) -> Result<Option<Result<Vec<SectionId>, ApplicationError>>, ApplicationError> {
        let Some((document, _)) = self.get_with_hash(id).await? else {
            return Ok(None);
        };
        Ok(Some(crate::application::body_order::body_order_ids(
            &document,
        )))
    }

    /// The document's canonical body order as depth-first section keys, or the exact error that
    /// function returns for this document. `Ok(None)` when this repository holds no body order.
    ///
    /// This is the same order as [`Self::body_order`] without turning each position into a
    /// `SectionId`: a caller that already holds the tree (`get_document_structure`) maps the keys
    /// itself, so the store never has to join every order row to the section table. The default
    /// computes it from the document, like [`Self::body_order`].
    async fn body_order_keys(
        &self,
        id: &DocumentId,
    ) -> Result<Option<Result<Vec<i64>, ApplicationError>>, ApplicationError> {
        let Some((document, _)) = self.get_with_hash(id).await? else {
            return Ok(None);
        };
        let Some(order) = self.body_order(id).await? else {
            return Ok(None);
        };
        let order = order?;
        Ok(Some(Ok(section_rows::body_order_keys(&document, &order))))
    }

    /// The header of one stored document. The default loads the whole document.
    async fn document_header(
        &self,
        id: &DocumentId,
    ) -> Result<Option<DocumentHeader>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .map(|(document, hash)| section_rows::header_of(&document, &hash)))
    }

    /// One section of the stored tree, by id. The default loads the whole document.
    async fn section_by_id(
        &self,
        id: &DocumentId,
        section_id: &SectionId,
    ) -> Result<Option<SectionRow>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .and_then(|(document, _)| section_rows::section_by_id(&document, section_id)))
    }

    /// One section of the stored tree, by its depth-first key. The default loads the whole document.
    async fn section_by_key(
        &self,
        id: &DocumentId,
        section_key: i64,
    ) -> Result<Option<SectionRow>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .and_then(|(document, _)| section_rows::section_by_key(&document, section_key)))
    }

    /// The sections whose keys are in `[from_key, to_key_inclusive]`, in ascending key order.
    /// The default loads the whole document.
    async fn sections_in_key_range(
        &self,
        id: &DocumentId,
        from_key: i64,
        to_key_inclusive: i64,
        limit: usize,
    ) -> Result<Vec<SectionRow>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .map_or_else(Vec::new, |(document, _)| {
                section_rows::sections_in_key_range(&document, from_key, to_key_inclusive, limit)
            }))
    }

    /// The children of `parent_key` (the root sections when it is `None`), in ascending key order.
    /// The default loads the whole document.
    async fn section_children(
        &self,
        id: &DocumentId,
        parent_key: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SectionRow>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .map_or_else(Vec::new, |(document, _)| {
                section_rows::section_children(&document, parent_key, limit)
            }))
    }

    /// The ancestors of `section_key`, root first and excluding the section itself. The default
    /// loads the whole document.
    async fn section_ancestors(
        &self,
        id: &DocumentId,
        section_key: i64,
    ) -> Result<Vec<SectionRow>, ApplicationError> {
        Ok(self
            .get_with_hash(id)
            .await?
            .map_or_else(Vec::new, |(document, _)| {
                section_rows::section_ancestors(&document, section_key)
            }))
    }

    /// The body-order window around `section_key`, or `Ok(None)` when the document has no stored
    /// body order or the section is not in it. A document whose body order could not be computed
    /// reports the same error `body_order` reports. The default loads the whole document.
    async fn body_order_window(
        &self,
        id: &DocumentId,
        section_key: i64,
        before: usize,
        after: usize,
    ) -> Result<Option<BodyOrderWindow>, ApplicationError> {
        let Some(order) = self.body_order(id).await? else {
            return Ok(None);
        };
        let order = order?;
        Ok(self.get_with_hash(id).await?.and_then(|(document, _)| {
            section_rows::body_order_window(&document, &order, section_key, before, after)
        }))
    }

    /// The body-order position of one section, or `Ok(None)` when the document has no stored body
    /// order or the section is not in it. A document whose body order could not be computed reports
    /// the same error `body_order` reports.
    ///
    /// This is exactly `body_order_window(id, section_key, 0, 0).map(|window| window.ord)` without
    /// the length of the whole order: a reader that only needs the position must not pay for a
    /// `COUNT(*)` over every order row. The default asks `body_order_window`.
    async fn body_order_position(
        &self,
        id: &DocumentId,
        section_key: i64,
    ) -> Result<Option<usize>, ApplicationError> {
        Ok(self
            .body_order_window(id, section_key, 0, 0)
            .await?
            .map(|window| window.ord))
    }

    /// The `section_key` at body-order position `ord`, or `Ok(None)` when the document has no
    /// stored body order or `ord` is past its end. The default loads the whole document.
    async fn body_order_at(
        &self,
        id: &DocumentId,
        ord: usize,
    ) -> Result<Option<i64>, ApplicationError> {
        let Some(order) = self.body_order(id).await? else {
            return Ok(None);
        };
        let order = order?;
        Ok(self
            .get_with_hash(id)
            .await?
            .and_then(|(document, _)| section_rows::body_order_at(&document, &order, ord)))
    }

    /// The number of sections in the stored body order, or `Ok(None)` when the document has none.
    /// The default loads the whole document.
    async fn body_order_len(&self, id: &DocumentId) -> Result<Option<usize>, ApplicationError> {
        let Some(order) = self.body_order(id).await? else {
            return Ok(None);
        };
        Ok(Some(order?.len()))
    }
}

/// The persisted paragraph and sentence units of one section, in source order, with their coverage records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionTextUnits {
    pub paragraphs: Vec<TextUnit>,
    /// `None` when the document has no paragraph coverage record for this section.
    pub paragraph_coverage: Option<ParagraphSectionCoverage>,
    pub sentences: Vec<SentenceTextUnit>,
    pub sentence_coverage: Vec<SentenceParagraphCoverage>,
}

impl SectionTextUnits {
    /// The same section slice that the read paths compute from full unit sets.
    pub fn from_sets(
        paragraphs: &ParagraphTextUnitSet,
        sentences: &SentenceTextUnitSet,
        section_id: &SectionId,
    ) -> Self {
        Self {
            paragraphs: paragraphs
                .units
                .iter()
                .filter(|unit| unit.owner_section_id == *section_id)
                .cloned()
                .collect(),
            paragraph_coverage: paragraphs
                .coverage
                .iter()
                .find(|coverage| coverage.owner_section_id == *section_id)
                .cloned(),
            sentences: sentences
                .units
                .iter()
                .filter(|unit| unit.owner_section_id == *section_id)
                .cloned()
                .collect(),
            sentence_coverage: sentences
                .coverage
                .iter()
                .filter(|coverage| coverage.owner_section_id == *section_id)
                .cloned()
                .collect(),
        }
    }
}

/// An owned unit of a section stream, decoded from a stored stream row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedStreamUnit {
    Paragraph(TextUnit),
    Sentence(SentenceTextUnit),
}

/// One stored stream item: its absolute position in the chosen policy's stream and the referenced unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredStreamItem {
    pub position: usize,
    pub unit: OwnedStreamUnit,
    pub content_class: ParagraphContentClass,
    pub degradation: Option<String>,
    pub char_count: usize,
}

/// The size and coverage of one section stream under one policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextUnitStreamSummary {
    pub total_items: usize,
    pub coverage: TextUnitEnumerationCoverage,
}

/// Which declared stream: one section's stream for one requested kind and coverage policy.
#[derive(Clone, Copy, Debug)]
pub struct TextUnitStreamKey<'a> {
    pub document_id: &'a DocumentId,
    pub section_id: &'a SectionId,
    pub kind: RequestedTextUnitKind,
    pub policy: TextUnitCoveragePolicy,
}

#[async_trait]
pub trait TextUnitIndex: Send + Sync {
    async fn replace_document(
        &self,
        document_id: &DocumentId,
        units: &[TextUnit],
    ) -> Result<(), ApplicationError>;

    async fn list_document(
        &self,
        document_id: &DocumentId,
    ) -> Result<Vec<TextUnit>, ApplicationError>;

    /// Persists both unit sets of a document. The document supplies the section texts and the
    /// document-level hashes the store keeps once.
    async fn replace_document_sets(
        &self,
        document: &Arc<Document>,
        paragraphs: Arc<ParagraphTextUnitSet>,
        sentences: Arc<SentenceTextUnitSet>,
    ) -> Result<(), ApplicationError>;

    /// Persists a document's segmentation without building whole-document unit sets. The default
    /// materializes the units and calls `replace_document_sets`.
    async fn replace_document_segmentation(
        &self,
        document: &Arc<Document>,
        segmentation: Arc<DocumentSegmentation>,
    ) -> Result<(), ApplicationError> {
        let normalized_document_hash = document.normalized_document_hash();
        let (paragraphs, sentences) = segmentation.materialize(document, &normalized_document_hash);
        self.replace_document_sets(document, Arc::new(paragraphs), Arc::new(sentences))
            .await
    }

    /// Persists a document's segmentation and the ingest fingerprint that produced it. Stores that
    /// do not track ingest metadata use the ordinary write; the SQLite store overrides this so the
    /// first read after a parser deploy can re-ingest without waiting for an explicit `open`.
    async fn replace_document_segmentation_with_ingest(
        &self,
        document: &Arc<Document>,
        segmentation: Arc<DocumentSegmentation>,
        _ingest_fingerprint: &str,
    ) -> Result<(), ApplicationError> {
        self.replace_document_segmentation(document, segmentation)
            .await
    }

    /// Units of one section as persisted by `replace_document_sets`, or `None` when this document's units are not
    /// stored for the current `TEXT_SEGMENTATION_VERSION`.
    async fn section_units(
        &self,
        document_id: &DocumentId,
        section_id: &SectionId,
    ) -> Result<Option<SectionTextUnits>, ApplicationError>;

    /// One stored unit of a section by its 1-based indices: a paragraph (`sentence_index` None) or a sentence.
    /// Err(StaleDocument) when the document's units are not stored; Ok(None) when stored but no such unit.
    async fn section_unit(
        &self,
        document_id: &DocumentId,
        section_id: &SectionId,
        kind: EffectiveTextUnitKind,
        paragraph_index: usize,
        sentence_index: Option<usize>,
    ) -> Result<Option<OwnedStreamUnit>, ApplicationError> {
        let Some(units) = self.section_units(document_id, section_id).await? else {
            return Err(stale_text_units(document_id));
        };
        Ok(match kind {
            EffectiveTextUnitKind::Paragraph => units
                .paragraphs
                .into_iter()
                .find(|unit| unit.paragraph_index == paragraph_index)
                .map(OwnedStreamUnit::Paragraph),
            EffectiveTextUnitKind::Sentence => units
                .sentences
                .into_iter()
                .find(|unit| {
                    unit.paragraph_index == paragraph_index
                        && Some(unit.sentence_index) == sentence_index
                })
                .map(OwnedStreamUnit::Sentence),
        })
    }

    /// `None` when the section's stream is not stored (open the document again).
    async fn section_stream_summary(
        &self,
        key: TextUnitStreamKey<'_>,
    ) -> Result<Option<TextUnitStreamSummary>, ApplicationError> {
        let TextUnitStreamKey {
            document_id,
            section_id,
            kind,
            policy,
        } = key;
        let Some(units) = self.section_units(document_id, section_id).await? else {
            return Ok(None);
        };
        let plan = plan_units(&units, section_id, kind)?;
        Ok(Some(TextUnitStreamSummary {
            total_items: match policy {
                TextUnitCoveragePolicy::PreserveSource => plan.entries.len(),
                TextUnitCoveragePolicy::EligibleOnly => {
                    plan.entries.iter().filter(|entry| entry.eligible).count()
                }
            },
            coverage: match policy {
                TextUnitCoveragePolicy::PreserveSource => plan.preserve_source,
                TextUnitCoveragePolicy::EligibleOnly => plan.eligible_only,
            },
        }))
    }

    /// Up to `limit` stream items. Forward: positions `position..` ascending. Backward: positions `..position`,
    /// returned in ascending order (the last `limit` items before `position`).
    async fn section_stream_items(
        &self,
        key: TextUnitStreamKey<'_>,
        direction: TextUnitDirection,
        position: usize,
        limit: usize,
    ) -> Result<Vec<StoredStreamItem>, ApplicationError> {
        let TextUnitStreamKey {
            document_id,
            section_id,
            kind,
            policy,
        } = key;
        let Some(units) = self.section_units(document_id, section_id).await? else {
            return Err(stale_text_units(document_id));
        };
        let plan = plan_units(&units, section_id, kind)?;
        // Number the chosen policy's stream densely, so PreserveSource and EligibleOnly positions are
        // both 0..total-1.
        let mut stream = Vec::new();
        let mut eligible_position = 0usize;
        for (preserve_position, entry) in plan.entries.iter().enumerate() {
            let stream_position = match policy {
                TextUnitCoveragePolicy::PreserveSource => preserve_position,
                TextUnitCoveragePolicy::EligibleOnly => {
                    if !entry.eligible {
                        continue;
                    }
                    let stream_position = eligible_position;
                    eligible_position += 1;
                    stream_position
                }
            };
            stream.push((stream_position, entry));
        }
        let total = stream.len();
        let (start, end) = match direction {
            TextUnitDirection::Forward => (position.min(total), (position + limit).min(total)),
            TextUnitDirection::Backward => {
                let end = position.min(total);
                (end.saturating_sub(limit), end)
            }
        };
        Ok(stream[start..end]
            .iter()
            .map(|(stream_position, entry)| StoredStreamItem {
                position: *stream_position,
                unit: owned_unit(entry.unit),
                content_class: entry.content_class,
                degradation: entry.degradation.map(str::to_owned),
                char_count: entry.char_count,
            })
            .collect())
    }

    /// The store's `doc_key` for `document_id`, the integer a v2 document handle carries.
    /// `None` when this document was never ingested into this store.
    async fn document_key(
        &self,
        _document_id: &DocumentId,
    ) -> Result<Option<i64>, ApplicationError> {
        Ok(None)
    }

    /// The document stored under `doc_key`, or `None` when no document has that key.
    async fn document_id_for_key(
        &self,
        _doc_key: i64,
    ) -> Result<Option<DocumentId>, ApplicationError> {
        Ok(None)
    }

    /// The document row stored under `doc_key`. The default derives it from
    /// [`Self::document_id_for_key`] and carries no ingest metadata; stores that keep the metadata
    /// beside the key override this without costing the handle path another query.
    async fn document_key_row(
        &self,
        doc_key: i64,
    ) -> Result<Option<DocumentKeyRow>, ApplicationError> {
        Ok(self
            .document_id_for_key(doc_key)
            .await?
            .map(|document_id| DocumentKeyRow {
                document_id,
                ingest_fingerprint: None,
            }))
    }

    /// Marks a document whose stored rows are already current but whose ingest metadata predates
    /// the columns that record it. Returns whether the metadata was written. This is repair metadata
    /// only: it never changes text, layout, keys or handles.
    async fn mark_ingest_fingerprint(
        &self,
        _document_id: &DocumentId,
        _ingest_fingerprint: &str,
        _handle_checksum: &str,
    ) -> Result<bool, ApplicationError> {
        Ok(false)
    }

    /// The stored remap of one stale handle under `source_checksum`, or `None` when the old unit was
    /// deleted, changed beyond whitespace, ambiguous, or never mapped.
    async fn handle_remap(
        &self,
        _doc_key: i64,
        _source_checksum: &str,
        _source: &HandleRemapUnit,
    ) -> Result<Option<HandleRemap>, ApplicationError> {
        Ok(None)
    }

    /// The remap of the stream item at `position` of one stale section stream. `position` is an
    /// item position, not the exclusive end a `b:` cursor carries; the caller subtracts one.
    async fn handle_remap_at_stream_position(
        &self,
        _doc_key: i64,
        _source_checksum: &str,
        _section_key: i64,
        _stream_kind: RequestedTextUnitKind,
        _position: usize,
    ) -> Result<Option<HandleRemap>, ApplicationError> {
        Ok(None)
    }

    /// The store's `section_key` for one section of `document_id`.
    /// `None` when this document or section was never ingested into this store.
    async fn section_key(
        &self,
        _document_id: &DocumentId,
        _section_id: &SectionId,
    ) -> Result<Option<i64>, ApplicationError> {
        Ok(None)
    }

    /// The section stored at `section_key` of `document_id`, or `None` when there is no such row.
    async fn section_id_for_key(
        &self,
        _document_id: &DocumentId,
        _section_key: i64,
    ) -> Result<Option<SectionId>, ApplicationError> {
        Ok(None)
    }

    /// The stream position of the unit with this kind and indices, if it is in the stream.
    async fn section_stream_position(
        &self,
        key: TextUnitStreamKey<'_>,
        unit_kind: EffectiveTextUnitKind,
        paragraph_index: usize,
        sentence_index: Option<usize>,
    ) -> Result<Option<usize>, ApplicationError> {
        let TextUnitStreamKey {
            document_id,
            section_id,
            kind,
            policy,
        } = key;
        let Some(units) = self.section_units(document_id, section_id).await? else {
            return Ok(None);
        };
        let plan = plan_units(&units, section_id, kind)?;
        let mut eligible_position = 0usize;
        for (preserve_position, entry) in plan.entries.iter().enumerate() {
            if policy == TextUnitCoveragePolicy::EligibleOnly && !entry.eligible {
                continue;
            }
            let position = match policy {
                TextUnitCoveragePolicy::PreserveSource => preserve_position,
                TextUnitCoveragePolicy::EligibleOnly => {
                    let position = eligible_position;
                    eligible_position += 1;
                    position
                }
            };
            if unit_matches(entry.unit, unit_kind, paragraph_index, sentence_index) {
                return Ok(Some(position));
            }
        }
        Ok(None)
    }
}

/// Plans a section stream from one section's persisted units.
fn plan_units<'a>(
    units: &'a SectionTextUnits,
    section_id: &SectionId,
    kind: RequestedTextUnitKind,
) -> Result<SectionStreamPlan<'a>, ApplicationError> {
    let paragraphs = units.paragraphs.iter().collect::<Vec<_>>();
    let sentences = units.sentences.iter().collect::<Vec<_>>();
    let sentence_coverage = units.sentence_coverage.iter().collect::<Vec<_>>();
    plan_section_stream(
        section_id,
        &paragraphs,
        units.paragraph_coverage.as_ref(),
        &sentences,
        &sentence_coverage,
        kind,
    )
}

fn owned_unit(unit: StreamUnit<'_>) -> OwnedStreamUnit {
    match unit {
        StreamUnit::Paragraph(unit) => OwnedStreamUnit::Paragraph(unit.clone()),
        StreamUnit::Sentence(unit) => OwnedStreamUnit::Sentence(unit.clone()),
    }
}

fn unit_matches(
    unit: StreamUnit<'_>,
    kind: EffectiveTextUnitKind,
    paragraph_index: usize,
    sentence_index: Option<usize>,
) -> bool {
    if unit.paragraph_index() != paragraph_index {
        return false;
    }
    match (kind, unit) {
        (EffectiveTextUnitKind::Paragraph, StreamUnit::Paragraph(_)) => sentence_index.is_none(),
        (EffectiveTextUnitKind::Sentence, StreamUnit::Sentence(unit)) => {
            Some(unit.sentence_index) == sentence_index
        }
        _ => false,
    }
}

fn stale_text_units(document_id: &DocumentId) -> ApplicationError {
    ApplicationError::StaleDocument(format!(
        "text units of document {} are not stored for {TEXT_SEGMENTATION_VERSION}; open the document again",
        document_id.0
    ))
}

#[async_trait]
pub trait SearchIndex: Send + Sync {
    fn supports_precise_lexical_candidates(&self) -> bool {
        self.tokenizer_version() != LEGACY_SEARCH_TOKENIZER_VERSION
    }

    fn tokenizer_version(&self) -> &'static str {
        LEGACY_SEARCH_TOKENIZER_VERSION
    }

    fn index_version(&self) -> &'static str {
        "none"
    }

    async fn index(&self, document: &Document) -> Result<(), ApplicationError>;

    /// Indexes `document` using the segmentation the caller already built from it, so the index does
    /// not segment it again. The default ignores the segmentation.
    async fn index_with_segmentation(
        &self,
        document: Arc<Document>,
        _normalized_document_hash: NormalizedDocumentHash,
        _segmentation: Arc<DocumentSegmentation>,
    ) -> Result<(), ApplicationError> {
        self.index(&document).await
    }

    async fn search(
        &self,
        document_id: &DocumentId,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, ApplicationError>;

    /// Starts warming whatever this index keeps per document so the first search after an open is
    /// fast. Synchronous and never blocking: it returns at once and does its work in the background,
    /// and it never reports anything to the caller — a failure to warm only means the first search
    /// pays what it pays today. The default does nothing.
    fn prewarm(
        &self,
        _document_id: &DocumentId,
        _normalized_document_hash: &NormalizedDocumentHash,
    ) {
    }

    async fn search_lexical(
        &self,
        _document_id: &DocumentId,
        _query: &str,
        _limit: usize,
    ) -> Result<LexicalScanResult, ApplicationError> {
        Err(ApplicationError::IndexFailed(
            "search adapter does not implement canonical lexical candidates".into(),
        ))
    }

    /// Lexical candidates for `query` over `document`, which the caller already loaded and whose
    /// normalized hash it already has. The default drops the document and asks
    /// [`Self::search_lexical`], which loads the document itself; an index that scans the stored
    /// section text overrides this so one `search_document` call loads the document once.
    async fn search_lexical_in(
        &self,
        document: &Document,
        _normalized_document_hash: &NormalizedDocumentHash,
        query: &str,
        limit: usize,
    ) -> Result<LexicalScanResult, ApplicationError> {
        self.search_lexical(&document.id, query, limit).await
    }
}
