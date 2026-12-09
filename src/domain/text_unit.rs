use sha2::{Digest, Sha256};

use super::{
    ContentHash, Document, DocumentId, NormalizedDocumentHash, NormalizedTextRange, SectionId,
    SegmentationError,
};

/// The shared sentence splitter's version. It is hashed into every document handle
/// (`handle_checksum`) and into every document's ingest fingerprint
/// (`current_ingest_fingerprint`), so a bump re-segments every stored document on its first
/// access and makes every older handle fail closed as `stale_handle`; #283 remaps the handles
/// whose text is provably unchanged.
///
/// v3 -> v4 is the deploy-time bump for #296 (`scl1`): after `。！？` and their ASCII forms the
/// run of closing brackets and quotes belongs to the sentence that just ended (`）」`, `.”`),
/// across a hard-wrap newline inside a paragraph, and a straight quote is classified by shape
/// instead of by count. The same bytes segment into different sentence ranges for every media
/// type - EPUB, HTML, Markdown, plain text and PDF alike - so every stored document re-segments
/// and every handle minted at v3 answers `stale_handle`.
///
/// v4 -> v5 is the deploy-time bump for the D3 segmentation work: #301 keeps the fullwidth and
/// halfwidth full stops `．`/`｡` ending a CJK sentence (with a following closer), #321 makes a
/// terminal mark before a comma and a terminal after a closer not end a sentence, and #309 (`ep7`)
/// cuts a quote or list item that holds paragraphs into one block per paragraph. The same bytes
/// segment into different ranges for every media type, so every stored document re-segments and
/// every handle minted at v4 answers `stale_handle`.
///
/// v5 -> v6 is the deploy-time bump for #337 (`fq7`): a closing quote stays with the sentence it
/// closes, so a quotation that opens in one sentence and closes after the next terminal becomes one
/// unit (up to the long-quote guard). The same bytes segment into different ranges for every media
/// type, so every stored document re-segments and every handle minted at v5 answers `stale_handle`.
pub const TEXT_SEGMENTATION_VERSION: &str = "text-segmentation/v6";
pub const TEXT_UNIT_ID_VERSION: &str = "text-unit-id/v1";

/// The PDF-only sentence rules layer (PDF-6g, #232): `et al.` stays inside its sentence
/// (R-A), and an uppercase multi-letter initials token such as `E.F.` or `K.R.` is not
/// terminal before an uppercase letter (R-I-U). Neither rule touches the fallback-guard
/// verdicts - a paragraph's eligibility is always judged on the same sentence ranges
/// `main` uses; the rules only re-cut the sentences of paragraphs already eligible.
/// It is *not* part of `TEXT_SEGMENTATION_VERSION`: the rules change boundaries only
/// inside PDF paragraphs, so only PDF document handles hash it into their checksum, which
/// makes every handle minted before the rules fail closed as `stale_handle` instead of
/// resolving to a different sentence.
///
/// v1 -> v2 is the deploy-time bump for the D2 PDF work merged since v1: #287 (`pdg1`) counts a
/// date once in the bibliographic guard and makes a caption over a mostly-numeric body a `table`
/// block, #288 (`sgr1`) keeps spaced decimals, dotted numbering and reference abbreviations
/// inside their sentence, and #292 (`pdg2`) narrows three missing-space glue rules that refused
/// clean prose. Together they change which units a PDF has, so every PDF handle minted at v1
/// fails closed; the bump is also in every document's ingest fingerprint, so a stored PDF
/// re-segments on first access. EPUB and Markdown handles move only with
/// `TEXT_SEGMENTATION_VERSION`.
///
/// v2 -> v3 is the deploy-time bump for the D3 PDF guard work: #315 (`pdg3`) stops a references
/// block from reading as a masthead and requires a strong marker for one, and #316 (`pdg4`) stops a
/// name that repeats across the document from reading as glue. Both are PDF-only narrowings of the
/// #139 fallback guard, so the same bytes segment into different units inside PDF paragraphs and
/// every PDF handle minted at v2 fails closed; the bump is also in every document's ingest
/// fingerprint, so a stored PDF re-segments on first access.
///
/// v3 -> v4 is the deploy-time bump for the D4 PDF unit work: #334 (`pdg5`) makes a caption in a
/// block's first two lines over a numeric body a `table`, and #339 (`fxr1`) attaches a unit that is
/// nothing but a numbering token to the unit that follows it. Both change which units a PDF has
/// inside its paragraphs, so every PDF handle minted at v3 fails closed; the bump is also in every
/// document's ingest fingerprint, so a stored PDF re-segments on first access.
pub const PDF_SENTENCE_RULES_VERSION: &str = "pdf-sentence-rules/v4";

const TEXT_UNIT_ID_DOMAIN: &[u8] = b"reading-mcp/text-unit-id/v1\0";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextUnitId(pub String);

impl AsRef<str> for TextUnitId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextUnitKind {
    Paragraph,
}

impl TextUnitKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Paragraph => "paragraph",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextUnit {
    pub id: TextUnitId,
    pub document_id: DocumentId,
    pub content_hash: ContentHash,
    pub normalized_document_hash: NormalizedDocumentHash,
    pub owner_section_id: SectionId,
    pub kind: TextUnitKind,
    /// Human-facing, 1-based Paragraph ordinal within the owner Section.
    pub paragraph_index: usize,
    /// Global deterministic traversal order within the normalized Document.
    pub source_order: usize,
    pub normalized_range: NormalizedTextRange,
    pub text: String,
    pub segmentation_version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParagraphContentClass {
    /// Persisted text has no strong native/non-prose signal. This is intentionally not a claim of
    /// parser-native prose provenance; it only enables deterministic fallback segmentation.
    ProseOrUnknown,
    NativeParagraph,
    /// Flat `normalized-block-model/v1` may suppress nested leaf blocks, so BlockQuote remains
    /// coarse until stronger nested/leaf evidence is persisted.
    BlockQuote,
    /// Flat `normalized-block-model/v1` may suppress nested leaf blocks, so ListItem remains
    /// coarse until stronger nested/leaf evidence is persisted.
    ListItem,
    CodeBlock,
    Preformatted,
    Table,
}

impl ParagraphContentClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProseOrUnknown => "prose_or_unknown",
            Self::NativeParagraph => "native_paragraph",
            Self::BlockQuote => "blockquote",
            Self::ListItem => "list_item",
            Self::CodeBlock => "code_block",
            Self::Preformatted => "preformatted",
            Self::Table => "table",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SentenceEligibility {
    Eligible,
    CoarseParagraphOnly,
}

impl SentenceEligibility {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eligible => "eligible",
            Self::CoarseParagraphOnly => "coarse_paragraph_only",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentenceTextUnit {
    pub id: TextUnitId,
    pub document_id: DocumentId,
    pub content_hash: ContentHash,
    pub normalized_document_hash: NormalizedDocumentHash,
    pub owner_section_id: SectionId,
    /// Human-facing, 1-based containing Paragraph ordinal within the owner Section.
    pub paragraph_index: usize,
    /// Human-facing, 1-based Sentence ordinal within the containing Paragraph.
    pub sentence_index: usize,
    /// Stable containing Paragraph TextUnit handle for container handoff.
    pub parent_paragraph_id: TextUnitId,
    /// Deterministic order within the document's Sentence stream.
    pub source_order: usize,
    pub normalized_range: NormalizedTextRange,
    pub text: String,
    pub segmentation_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParagraphSectionCoverage {
    pub owner_section_id: SectionId,
    pub owner_chars: usize,
    pub paragraph_chars: usize,
    pub separator_chars: usize,
    pub paragraph_count: usize,
    pub native_paragraph_chars: usize,
    pub native_structural_container_chars: usize,
    pub native_non_prose_chars: usize,
    pub fallback_chars: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParagraphTextUnitSet {
    pub normalized_document_hash: NormalizedDocumentHash,
    pub units: Vec<TextUnit>,
    pub coverage: Vec<ParagraphSectionCoverage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentenceParagraphCoverage {
    pub owner_section_id: SectionId,
    pub paragraph_id: TextUnitId,
    pub paragraph_index: usize,
    pub content_class: ParagraphContentClass,
    pub eligibility: SentenceEligibility,
    pub paragraph_chars: usize,
    pub sentence_chars: usize,
    pub separator_chars: usize,
    pub coarse_only_chars: usize,
    pub sentence_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentenceTextUnitSet {
    pub normalized_document_hash: NormalizedDocumentHash,
    pub units: Vec<SentenceTextUnit>,
    pub coverage: Vec<SentenceParagraphCoverage>,
}

impl Document {
    pub fn try_paragraph_text_units(&self) -> Result<ParagraphTextUnitSet, SegmentationError> {
        Ok(self.try_text_unit_sets()?.0)
    }

    pub fn paragraph_text_units(&self) -> ParagraphTextUnitSet {
        self.try_paragraph_text_units()
            .expect("canonical normalized block map must be valid for TextUnit materialization")
    }

    pub fn try_sentence_text_units(&self) -> Result<SentenceTextUnitSet, SegmentationError> {
        Ok(self.try_text_unit_sets()?.1)
    }

    pub fn sentence_text_units(&self) -> SentenceTextUnitSet {
        self.try_sentence_text_units()
            .expect("canonical normalized block map must be valid for Sentence materialization")
    }

    /// Builds both unit sets from one segmentation of the persisted block evidence.
    pub fn try_text_unit_sets(
        &self,
    ) -> Result<(ParagraphTextUnitSet, SentenceTextUnitSet), SegmentationError> {
        let segmentation = self.try_segmentation()?;
        let normalized_document_hash = self.normalized_document_hash();
        Ok(segmentation.materialize(self, &normalized_document_hash))
    }
}

pub(crate) fn paragraph_text_unit_id(
    document_id: &DocumentId,
    normalized_document_hash: &NormalizedDocumentHash,
    owner_section_id: &SectionId,
    paragraph_index: usize,
    range: NormalizedTextRange,
) -> TextUnitId {
    let mut hasher = Sha256::new();
    hasher.update(TEXT_UNIT_ID_DOMAIN);
    hash_text(&mut hasher, document_id.0.as_str());
    hash_text(&mut hasher, normalized_document_hash.as_ref());
    hash_text(&mut hasher, owner_section_id.0.as_str());
    hash_text(&mut hasher, TextUnitKind::Paragraph.as_str());
    hash_usize(&mut hasher, paragraph_index);
    hash_usize(&mut hasher, range.start());
    hash_usize(&mut hasher, range.end());
    hash_text(&mut hasher, TEXT_SEGMENTATION_VERSION);
    TextUnitId(format!("tu1:{}", crate::hex::hex_lower(hasher.finalize())))
}

pub(crate) fn sentence_text_unit_id(
    document_id: &DocumentId,
    normalized_document_hash: &NormalizedDocumentHash,
    owner_section_id: &SectionId,
    paragraph_index: usize,
    sentence_index: usize,
    range: NormalizedTextRange,
) -> TextUnitId {
    let mut hasher = Sha256::new();
    hasher.update(TEXT_UNIT_ID_DOMAIN);
    hash_text(&mut hasher, document_id.0.as_str());
    hash_text(&mut hasher, normalized_document_hash.as_ref());
    hash_text(&mut hasher, owner_section_id.0.as_str());
    hash_text(&mut hasher, "sentence");
    hash_usize(&mut hasher, paragraph_index);
    hash_usize(&mut hasher, sentence_index);
    hash_usize(&mut hasher, range.start());
    hash_usize(&mut hasher, range.end());
    hash_text(&mut hasher, TEXT_SEGMENTATION_VERSION);
    TextUnitId(format!("tu1:{}", crate::hex::hex_lower(hasher.finalize())))
}

fn hash_text(hasher: &mut Sha256, value: &str) {
    hash_usize(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn hash_usize(hasher: &mut Sha256, value: usize) {
    let value = u64::try_from(value).expect("text-unit identity values must fit in u64");
    hasher.update(value.to_be_bytes());
}
