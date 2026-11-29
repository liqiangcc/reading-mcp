use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Document, OcrDerivation, Section};

/// Changes whenever the same bytes normalize to a different document. It is part of the parsed cache
/// key (`CachingParser::cache_key`) and of the stored open-result key, and a persisted document
/// stamped with another value refuses to load (`StaleDocument`), so the source must be reopened.
///
/// v11 -> v12 is the deploy-time bump for the D3 EPUB outline work: #312 (`ux1a`) accepts a
/// navigation document that declares a doctype (it used to be rejected, so the outline fell back to
/// the spine), #323 (`ux1b`) titles an unheaded page from its navigation entry instead of
/// `epub:<path>`, and #326 (`ux1c`) nests an in-chapter heading under the chapter the navigation
/// names instead of the heading it happens to follow. A section's title and level are hashed into
/// the normalized document hash (`hash_section`), so every handle of an affected EPUB changes; its
/// unit text is unchanged, so `handle_remap_v1` supplies the `retry`.
pub const NORMALIZATION_VERSION: &str = "reading-mcp-normalization/v12";
pub const NORMALIZED_DOCUMENT_HASH_VERSION: &str = "normalized-document-hash/v3";
pub const NORMALIZED_TEXT_COORDINATE_SPACE: &str = "section-content-unicode-scalar/v1";

const NORMALIZED_DOCUMENT_HASH_DOMAIN: &[u8] = b"reading-mcp/normalized-document-hash/v3\0";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct NormalizedDocumentHash(pub String);

impl fmt::Display for NormalizedDocumentHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for NormalizedDocumentHash {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct NormalizedTextRange {
    start: usize,
    end: usize,
}

impl NormalizedTextRange {
    pub fn new(start: usize, end: usize) -> Result<Self, NormalizedTextRangeError> {
        if start > end {
            return Err(NormalizedTextRangeError::StartAfterEnd { start, end });
        }
        Ok(Self { start, end })
    }

    pub const fn start(self) -> usize {
        self.start
    }

    pub const fn end(self) -> usize {
        self.end
    }

    pub const fn len(self) -> usize {
        self.end - self.start
    }

    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub fn validate_for_text(self, owner_text: &str) -> Result<(), NormalizedTextRangeError> {
        self.validate_for_text_len(owner_text.chars().count())
    }

    /// The same check as [`Self::validate_for_text`], given the owner text's Unicode scalar count
    /// instead of the text, so a caller that only needs the length never reads the text.
    pub fn validate_for_text_len(self, owner_len: usize) -> Result<(), NormalizedTextRangeError> {
        if self.end > owner_len {
            return Err(NormalizedTextRangeError::OutOfBounds {
                start: self.start,
                end: self.end,
                owner_len,
            });
        }
        Ok(())
    }

    pub fn slice(self, owner_text: &str) -> Result<&str, NormalizedTextRangeError> {
        self.validate_for_text(owner_text)?;
        let start_byte = byte_offset_for_scalar(owner_text, self.start);
        let end_byte = byte_offset_for_scalar(owner_text, self.end);
        Ok(&owner_text[start_byte..end_byte])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NormalizedTextRangeError {
    StartAfterEnd {
        start: usize,
        end: usize,
    },
    OutOfBounds {
        start: usize,
        end: usize,
        owner_len: usize,
    },
}

impl fmt::Display for NormalizedTextRangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartAfterEnd { start, end } => write!(
                formatter,
                "normalized range start {start} exceeds end {end}"
            ),
            Self::OutOfBounds {
                start,
                end,
                owner_len,
            } => write!(
                formatter,
                "normalized range [{start}, {end}) exceeds owner text length {owner_len}"
            ),
        }
    }
}

impl Error for NormalizedTextRangeError {}

const SCALAR_INDEX_STRIDE: usize = 64;

/// Byte offsets of one text's Unicode scalars, sampled every `SCALAR_INDEX_STRIDE` scalars. Built once in O(n),
/// it slices any `NormalizedTextRange` of that text in O(range) instead of rescanning the text from its start.
pub struct NormalizedTextIndex<'a> {
    text: &'a str,
    checkpoints: Vec<usize>,
    char_len: usize,
}

impl<'a> NormalizedTextIndex<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut checkpoints = Vec::with_capacity(text.len() / SCALAR_INDEX_STRIDE + 1);
        let mut char_len = 0;
        for (scalar, (byte, _)) in text.char_indices().enumerate() {
            if scalar % SCALAR_INDEX_STRIDE == 0 {
                checkpoints.push(byte);
            }
            char_len = scalar + 1;
        }
        Self {
            text,
            checkpoints,
            char_len,
        }
    }

    pub fn char_len(&self) -> usize {
        self.char_len
    }

    /// Same result and error as `range.slice(text)`.
    pub fn slice(&self, range: NormalizedTextRange) -> Result<&'a str, NormalizedTextRangeError> {
        if range.end() > self.char_len {
            return Err(NormalizedTextRangeError::OutOfBounds {
                start: range.start(),
                end: range.end(),
                owner_len: self.char_len,
            });
        }
        Ok(&self.text[self.byte_offset(range.start())..self.byte_offset(range.end())])
    }

    fn byte_offset(&self, scalar: usize) -> usize {
        if scalar >= self.char_len {
            return self.text.len();
        }
        let base = self.checkpoints[scalar / SCALAR_INDEX_STRIDE];
        let (offset, _) = self.text[base..]
            .char_indices()
            .nth(scalar % SCALAR_INDEX_STRIDE)
            .expect("a scalar below char_len has a byte offset");
        base + offset
    }
}

impl Document {
    pub fn normalized_document_hash(&self) -> NormalizedDocumentHash {
        let mut hasher = Sha256::new();
        hasher.update(NORMALIZED_DOCUMENT_HASH_DOMAIN);
        hash_usize(&mut hasher, self.root_sections.len());
        for section in &self.root_sections {
            hash_section(&mut hasher, section);
        }
        hash_normalized_block_projection(&mut hasher, self);
        // OCR-derived identity and original-page bindings are typed derivation
        // inputs. Bind an explicit absent marker for native/non-derived docs.
        hasher.update(b"binding-map\0");
        match self.original_source_binding_map() {
            Ok(Some(map)) => {
                let bytes = serde_json::to_vec(&map).expect("binding map serializes");
                hash_bytes(&mut hasher, &bytes);
            }
            Ok(None) => hasher.update(b"absent\0"),
            Err(error) => {
                hasher.update(b"invalid\0");
                hash_text(&mut hasher, &error.to_string());
            }
        }
        hasher.update(b"typed-ocr-derivation\0");
        match OcrDerivation::from_metadata(&self.metadata) {
            Ok(Some(value)) => {
                hasher.update([1]);
                let encoded = serde_json::to_vec(&value).expect("typed OCR derivation serializes");
                hash_bytes(&mut hasher, &encoded);
            }
            Ok(None) => hasher.update([0]),
            Err(error) => {
                hasher.update([2]);
                hash_text(&mut hasher, &error);
            }
        }
        NormalizedDocumentHash(format!(
            "sha256:{}",
            crate::hex::hex_lower(hasher.finalize())
        ))
    }
}

impl Section {
    pub fn normalized_text_len(&self) -> usize {
        self.content.chars().count()
    }

    pub fn normalized_text_index(&self) -> NormalizedTextIndex<'_> {
        NormalizedTextIndex::new(&self.content)
    }

    pub fn validate_normalized_range(
        &self,
        range: NormalizedTextRange,
    ) -> Result<(), NormalizedTextRangeError> {
        range.validate_for_text(&self.content)
    }

    pub fn normalized_text_slice(
        &self,
        range: NormalizedTextRange,
    ) -> Result<&str, NormalizedTextRangeError> {
        range.slice(&self.content)
    }
}

fn hash_section(hasher: &mut Sha256, section: &Section) {
    hasher.update(b"section\0");
    hash_text(hasher, &section.id.0);
    hash_optional_text(
        hasher,
        section.parent_id.as_ref().map(|value| value.0.as_str()),
    );
    hash_text(hasher, &section.title);
    hasher.update([section.level]);
    hash_text(hasher, &section.content);
    hash_usize(hasher, section.children.len());
    for child in &section.children {
        hash_section(hasher, child);
    }
}

fn hash_normalized_block_projection(hasher: &mut Sha256, document: &Document) {
    hasher.update(b"normalized-block-map\0");
    match document.normalized_block_map() {
        Ok(None) => hasher.update(b"absent\0"),
        Ok(Some(map)) => {
            hasher.update(b"present\0");
            hash_text(hasher, &map.schema_version);
            hash_usize(hasher, map.blocks.len());
            for block in map.blocks {
                hasher.update(b"block\0");
                hash_text(hasher, &block.owner_section_id.0);
                hash_usize(hasher, block.block_index);
                hash_usize(hasher, block.source_order);
                hash_text(hasher, block.kind.as_str());
                hash_usize(hasher, block.normalized_range.start());
                hash_usize(hasher, block.normalized_range.end());
            }
        }
        Err(error) => {
            hasher.update(b"invalid\0");
            hash_text(hasher, &error.to_string());
        }
    }
}

fn hash_text(hasher: &mut Sha256, value: &str) {
    hash_usize(hasher, value.len());
    hasher.update(value.as_bytes());
}

fn hash_bytes(hasher: &mut Sha256, value: &[u8]) {
    hash_usize(hasher, value.len());
    hasher.update(value);
}

fn hash_optional_text(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hash_text(hasher, value);
        }
        None => hasher.update([0]),
    }
}

fn hash_usize(hasher: &mut Sha256, value: usize) {
    let value = u64::try_from(value).expect("normalized document size must fit in u64");
    hasher.update(value.to_be_bytes());
}

fn byte_offset_for_scalar(text: &str, scalar_index: usize) -> usize {
    match text.char_indices().nth(scalar_index) {
        Some((byte_index, _)) => byte_index,
        None => text.len(),
    }
}
