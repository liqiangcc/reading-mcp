use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod normalized_block;
mod normalized_text;
mod ocr;
mod ocr_observations;
mod original_source;
mod segmentation;
pub(crate) mod segmentation_rehearsal;
mod text_locator;
mod text_unit;

pub use normalized_block::{
    NORMALIZED_BLOCK_COUNT_METADATA_KEY, NORMALIZED_BLOCK_MAP_METADATA_KEY,
    NORMALIZED_BLOCK_MAP_VERSION_METADATA_KEY, NORMALIZED_BLOCK_MODEL_VERSION, NormalizedBlock,
    NormalizedBlockKind, NormalizedBlockMap, NormalizedBlockMapError, NormalizedBlockProvenance,
};
pub use normalized_text::{
    NORMALIZATION_VERSION, NORMALIZED_DOCUMENT_HASH_VERSION, NORMALIZED_TEXT_COORDINATE_SPACE,
    NormalizedDocumentHash, NormalizedTextIndex, NormalizedTextRange, NormalizedTextRangeError,
};
pub use ocr::{
    DependencyFingerprint, OcrConfig, OcrDerivation, OcrEvidenceRecord, OcrPageBinding,
    OcrRetryPolicy, OcrRuntimeIdentity, OcrRuntimePackageIdentity,
};
#[cfg(test)]
pub(crate) use ocr_observations::mixed_order_fixture;
pub use ocr_observations::{
    MixedOrderEntry, OcrEvidenceBlob, OcrPageObservations, OcrVisualAttempt, OcrVisualBinding,
    OcrVisualFailure, OcrVisualMove, OcrVisualParagraphMerge, OcrVisualProjection,
    OcrVisualRawAttempt, OcrVisualRawBox, OcrVisualRawResult, OcrVisualRegion, OcrVisualTensor,
    OcrVisualTerminalOrder,
};
pub use original_source::{
    ORIGINAL_SOURCE_BINDING_COUNT_METADATA_KEY, ORIGINAL_SOURCE_BINDING_METADATA_KEY,
    ORIGINAL_SOURCE_BINDING_MODEL_VERSION, ORIGINAL_SOURCE_BINDING_VERSION_METADATA_KEY,
    OriginalSourceBinding, OriginalSourceBindingError, OriginalSourceBindingMap,
    OriginalSourceTarget,
};
#[doc(hidden)]
pub use segmentation::SEGMENTATION_BUILDS;
pub use segmentation::{
    DocumentSegmentation, ParagraphBoundary, SectionSegmentation, SegmentationError,
    SentenceBoundary, SentenceCoverageBoundary,
};
#[doc(hidden)]
pub use segmentation::{
    ParagraphBoundarySource, ParagraphCandidate, fallback_guard_can_fire,
    looks_like_unreliable_fallback_text_unguarded, paragraph_content_class_in_section,
    paragraph_content_class_whole_map_scan, section_paragraph_candidates_indexed,
    section_paragraph_candidates_linear_scan,
};
pub use text_locator::TextLocator;
pub use text_unit::{
    PDF_SENTENCE_RULES_VERSION, ParagraphContentClass, ParagraphSectionCoverage,
    ParagraphTextUnitSet, SentenceEligibility, SentenceParagraphCoverage, SentenceTextUnit,
    SentenceTextUnitSet, TEXT_SEGMENTATION_VERSION, TEXT_UNIT_ID_VERSION, TextUnit, TextUnitId,
    TextUnitKind,
};
pub(crate) use text_unit::{paragraph_text_unit_id, sentence_text_unit_id};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct DocumentId(pub String);

impl DocumentId {
    /// The identity of a document: `doc:sha256:` over the source, a NUL byte and the content hash.
    pub fn derive(source: &DocumentSource, content_hash: &ContentHash) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(source.0.as_bytes());
        hasher.update(b"\0");
        hasher.update(content_hash.0.as_bytes());
        let digest = hasher.finalize();
        DocumentId(format!("doc:sha256:{}", crate::hex::hex_lower(digest)))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct SectionId(pub String);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct DocumentSource(pub String);

impl DocumentSource {
    /// Whether the source is an HTTP(S) URL — the routing predicate the
    /// retriever router and the source-view use case share.
    pub fn is_http(&self) -> bool {
        let value = self.0.trim().to_ascii_lowercase();
        value.starts_with("https://") || value.starts_with("http://")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct MediaType(pub String);

impl MediaType {
    /// The media type without parameters, trimmed: `text/html; charset=utf-8` -> `text/html`.
    pub fn essence(&self) -> &str {
        self.0.split(';').next().unwrap_or_default().trim()
    }

    /// Whether the essence is `application/pdf`, ignoring ASCII case.
    pub fn is_pdf(&self) -> bool {
        self.essence().eq_ignore_ascii_case("application/pdf")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ContentHash(pub String);

impl ContentHash {
    /// The content hash of raw bytes: `sha256:` followed by the lowercase hex digest.
    pub fn of_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        ContentHash(format!("sha256:{}", crate::hex::hex_lower(digest)))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Location {
    pub page: Option<u32>,
    pub chapter: Option<String>,
    pub section_path: Vec<String>,
    pub anchor: Option<String>,
    pub paragraph: Option<u32>,
    /// Legacy parser-defined/source coordinate. This is not a normalized
    /// `Section.content` range and must not be silently reinterpreted as one.
    pub char_start: Option<usize>,
    /// Legacy parser-defined/source coordinate. This is not a normalized
    /// `Section.content` range and must not be silently reinterpreted as one.
    pub char_end: Option<usize>,
    pub native_location: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub id: SectionId,
    pub parent_id: Option<SectionId>,
    pub title: String,
    pub level: u8,
    pub content: String,
    pub location: Location,
    pub children: Vec<Section>,
}

impl Section {
    pub fn find(&self, id: &SectionId) -> Option<&Section> {
        if &self.id == id {
            return Some(self);
        }

        self.children.iter().find_map(|child| child.find(id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub id: DocumentId,
    pub source: DocumentSource,
    pub title: String,
    pub media_type: MediaType,
    pub content_hash: ContentHash,
    pub metadata: BTreeMap<String, String>,
    pub root_sections: Vec<Section>,
}

impl Document {
    pub fn find_section(&self, id: &SectionId) -> Option<&Section> {
        self.root_sections
            .iter()
            .find_map(|section| section.find(id))
    }

    pub fn section_count(&self) -> usize {
        fn count(section: &Section) -> usize {
            1 + section.children.iter().map(count).sum::<usize>()
        }

        self.root_sections.iter().map(count).sum()
    }
}
