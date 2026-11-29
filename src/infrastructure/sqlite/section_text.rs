use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use rusqlite::{Connection, OptionalExtension, params};

use crate::application::ports::ApplicationError;
use crate::domain::{Document, DocumentId, NormalizedDocumentHash, TEXT_SEGMENTATION_VERSION};

use super::schema::has_table;
use super::{collect_sections, repository_error};

/// The `content_store` value of a `document_json` row that keeps no section text inline: every
/// section's text is in `section_text_v3` for the same document version.
pub(super) const SECTION_TEXT_CONTENT_STORE: &str = "section_text_v3";

/// The `encoding` of a `section_text_v3` chunk that is the raw UTF-8 bytes of the chunk.
const SECTION_TEXT_ENCODING_RAW: i64 = 0;

/// The `encoding` of a `section_text_v3` chunk that is the UTF-8 bytes of the chunk compressed in
/// zlib format (RFC 1950), which `zlib.decompress` of Python reads.
pub(super) const SECTION_TEXT_ENCODING_ZLIB: i64 = 1;

/// The zlib level a section text chunk is compressed at: the fastest level whose output stays within
/// 15% of the best level on 宋史 and en-novel. Measured in CI; see the level table in the DISK-1 PR.
const SECTION_TEXT_ZLIB_LEVEL: u32 = 6;

/// A chunk is stored raw unless zlib makes it at least this many percent smaller, so text that does
/// not compress never grows on disk.
const SECTION_TEXT_MIN_SAVING_PERCENT: usize = 5;

/// How much larger a compressed chunk is assumed to be once decompressed, for the scan warm's byte
/// budget: a zlib chunk of natural-language text holds about three times its stored size. The budget
/// only decides whether a warm starts, and the scan text store enforces the exact cap on every
/// insert, so an estimate is enough here and no chunk is decompressed just to be measured.
pub(super) const SECTION_TEXT_ZLIB_EXPANSION_ESTIMATE: usize = 3;

/// The `metadata_store` value of a `document_json` row that keeps its heavy metadata entries in
/// `document_meta_v2`, compressed. A row without the key keeps every entry inline, which is what
/// every row written before the split and a row whose entries are all light write.
pub(super) const DOCUMENT_META_STORE: &str = "document_meta_v2";

/// The `metadata_store` value #205-#209 wrote: heavy entries in `document_meta_v1`, uncompressed.
/// Rows of that shape are still read, and a save replaces them.
pub(super) const DOCUMENT_META_STORE_V1: &str = "document_meta_v1";

/// The `encoding` of a `document_meta_v2` value that is the raw UTF-8 bytes of the entry.
const DOCUMENT_META_ENCODING_RAW: &str = "raw";

/// The `encoding` of a `document_meta_v2` value that is the UTF-8 bytes of the entry compressed in
/// zlib format (RFC 1950), which `zlib.decompress` of Python reads.
const DOCUMENT_META_ENCODING_ZLIB: &str = "zlib";

/// The zlib level a heavy entry is compressed at: the fastest level whose output stays within 10%
/// of the best level on 宋史's `normalized_block_map` (19.1 MB raw). Measured in CI; see the level
/// table in the R1c-2 PR.
const DOCUMENT_META_ZLIB_LEVEL: u32 = 6;

/// A metadata value longer than this many bytes goes to `document_meta_v2` instead of
/// `document_json`. The large maps of a book (`normalized_block_map`, `epub_structure_map`,
/// `original_source_binding_map`) are megabytes; the small ones that a reader looks at per call
/// (`content_encoding`, `parser`, page counts) are well under a kilobyte.
const METADATA_HEAVY_BYTES: usize = 1024;

/// The chunk size the metadata compressor is fed in: one stream, no whole-value copy.
const METADATA_COMPRESS_CHUNK_BYTES: usize = 1024 * 1024;

/// The error an unknown `metadata_store` value is: the row needs an explicit source reopen, like
/// every other stale row.
pub(super) fn unknown_metadata_store(store: &str) -> ApplicationError {
    ApplicationError::StaleDocument(format!(
        "persisted document keeps its metadata in unknown store {store}; explicit source reopen required"
    ))
}

/// Splits a document's metadata into the entries that stay inline in `document_json` and the heavy
/// ones that `document_meta_v2` holds.
///
/// The heavy entries are borrowed, not cloned: their values are the largest facts a document has
/// (the 19 MB normalized block map of 宋史), they are only ever streamed into the compressor, and a
/// clone of them is a second copy that lives as long as the save does — 3.7 MiB of en-novel's
/// 18.3 MiB heap peak in MEM-2a. The borrow ends with `save_shared`'s call, so nothing outlives the
/// document the caller handed in.
pub(super) fn split_metadata(
    metadata: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<(&str, &str)>) {
    let mut light = BTreeMap::new();
    let mut heavy = Vec::new();
    for (key, value) in metadata {
        if value.len() > METADATA_HEAVY_BYTES {
            heavy.push((key.as_str(), value.as_str()));
        } else {
            light.insert(key.clone(), value.clone());
        }
    }
    (light, heavy)
}

/// The `(encoding, value)` a heavy metadata entry is stored as: the UTF-8 bytes of the entry
/// compressed in zlib format. The encoder streams the value in [`METADATA_COMPRESS_CHUNK_BYTES`]
/// chunks into one stream, so compressing a multi-megabyte map does not allocate a second copy of
/// it.
pub(super) fn encode_metadata_value(
    value: &str,
) -> Result<(&'static str, Vec<u8>), ApplicationError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(DOCUMENT_META_ZLIB_LEVEL));
    for chunk in value.as_bytes().chunks(METADATA_COMPRESS_CHUNK_BYTES) {
        encoder.write_all(chunk).map_err(|error| {
            ApplicationError::RepositoryFailed(format!("metadata compression failed: {error}"))
        })?;
    }
    let blob = encoder.finish().map_err(|error| {
        ApplicationError::RepositoryFailed(format!("metadata compression failed: {error}"))
    })?;
    Ok((DOCUMENT_META_ENCODING_ZLIB, blob))
}

/// The exact UTF-8 string of one stored metadata value, decompressed when `encoding` says so. A
/// blob that is not valid zlib data, or does not decode to UTF-8, is a corrupt row: an error that
/// names it, never a panic.
pub(super) fn decode_metadata_value(
    document_id: &DocumentId,
    key: &str,
    encoding: &str,
    blob: &[u8],
) -> Result<String, ApplicationError> {
    let bytes = match encoding {
        DOCUMENT_META_ENCODING_RAW => blob.to_vec(),
        DOCUMENT_META_ENCODING_ZLIB => {
            let mut bytes = Vec::new();
            ZlibDecoder::new(blob)
                .read_to_end(&mut bytes)
                .map_err(|error| corrupt_metadata_entry(document_id, key, &error.to_string()))?;
            bytes
        }
        encoding => {
            return Err(corrupt_metadata_entry(
                document_id,
                key,
                &format!("unknown encoding {encoding}"),
            ));
        }
    };
    String::from_utf8(bytes)
        .map_err(|error| corrupt_metadata_entry(document_id, key, &error.to_string()))
}

/// The error of a metadata blob that cannot be decoded: the row needs a reopen, but the message
/// says what is broken first.
fn corrupt_metadata_entry(document_id: &DocumentId, key: &str, reason: &str) -> ApplicationError {
    ApplicationError::RepositoryFailed(format!(
        "stored metadata entry {key} of document {} cannot be decoded: {reason}",
        document_id.0
    ))
}

/// The `(encoding, data)` a section text chunk is stored as: the UTF-8 bytes of the chunk compressed
/// in zlib format, or the raw bytes when compression does not make the chunk at least
/// [`SECTION_TEXT_MIN_SAVING_PERCENT`] smaller. One chunk is compressed at a time, so a document's
/// text is never copied in full.
pub(super) fn encode_text_chunk(text: &str) -> Result<(i64, Vec<u8>), ApplicationError> {
    let raw = text.as_bytes();
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(SECTION_TEXT_ZLIB_LEVEL));
    encoder
        .write_all(raw)
        .map_err(|error| text_chunk_error(&format!("compression failed: {error}")))?;
    let blob = encoder
        .finish()
        .map_err(|error| text_chunk_error(&format!("compression failed: {error}")))?;
    if blob.len() * 100 <= raw.len() * (100 - SECTION_TEXT_MIN_SAVING_PERCENT) {
        Ok((SECTION_TEXT_ENCODING_ZLIB, blob))
    } else {
        Ok((SECTION_TEXT_ENCODING_RAW, raw.to_vec()))
    }
}

/// The exact UTF-8 string of one stored section text chunk, decompressed when `encoding` says so. A
/// blob that is not valid zlib data, or does not decode to UTF-8, is a corrupt row: an error that
/// names it, never a panic.
pub(super) fn decode_text_chunk(encoding: i64, data: &[u8]) -> Result<String, ApplicationError> {
    let bytes = match encoding {
        SECTION_TEXT_ENCODING_RAW => Cow::Borrowed(data),
        SECTION_TEXT_ENCODING_ZLIB => {
            let mut bytes = Vec::new();
            ZlibDecoder::new(data)
                .read_to_end(&mut bytes)
                .map_err(|error| text_chunk_error(&format!("decompression failed: {error}")))?;
            Cow::Owned(bytes)
        }
        encoding => {
            return Err(text_chunk_error(&format!("unknown encoding {encoding}")));
        }
    };
    String::from_utf8(bytes.into_owned())
        .map_err(|error| text_chunk_error(&format!("not UTF-8: {error}")))
}

/// The error of a section text chunk that cannot be encoded or decoded. It carries no document or
/// section id: the caller adds the context its own error style names.
fn text_chunk_error(reason: &str) -> ApplicationError {
    ApplicationError::RepositoryFailed(format!(
        "stored section text chunk cannot be read: {reason}"
    ))
}

/// Whether `document`'s section text is stored in `section_text_v3` for exactly this document
/// version, so that `document_json` may leave it out: the unit row names this document and hash for
/// the current `TEXT_SEGMENTATION_VERSION`, and `section_layout_v2` holds exactly one row per
/// section, in depth-first document order, whose `char_len` is that section's char count.
pub(super) fn section_text_is_stored(
    connection: &Connection,
    document: &Document,
    normalized_document_hash: &NormalizedDocumentHash,
) -> Result<bool, ApplicationError> {
    if !has_table(connection, "text_unit_documents_v2")?
        || !has_table(connection, "section_layout_v2")?
    {
        return Ok(false);
    }
    let stored = connection
        .query_row(
            "SELECT doc_key, normalized_document_hash, segmentation_version
               FROM text_unit_documents_v2
              WHERE document_id = ?1",
            params![&document.id.0],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(repository_error)?;
    let Some((doc_key, stored_hash, segmentation_version)) = stored else {
        return Ok(false);
    };
    if stored_hash != normalized_document_hash.as_ref()
        || segmentation_version != TEXT_SEGMENTATION_VERSION
    {
        return Ok(false);
    }
    let mut ordered_sections = Vec::new();
    collect_sections(&document.root_sections, &mut ordered_sections);
    let char_lens = section_char_lens(connection, doc_key)?;
    if char_lens.len() != ordered_sections.len() {
        return Ok(false);
    }
    for (section, char_len) in ordered_sections.iter().zip(char_lens) {
        if usize::try_from(char_len).ok() != Some(section.normalized_text_len()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The `char_len` of one document's `section_layout_v2` rows, in `section_key` order.
pub(super) fn section_char_lens(
    connection: &Connection,
    doc_key: i64,
) -> Result<Vec<i64>, ApplicationError> {
    let mut statement = connection
        .prepare("SELECT char_len FROM section_layout_v2 WHERE doc_key = ?1 ORDER BY section_key")
        .map_err(repository_error)?;
    let rows = statement
        .query_map(params![doc_key], |row| row.get::<_, i64>(0))
        .map_err(repository_error)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(repository_error)
}
