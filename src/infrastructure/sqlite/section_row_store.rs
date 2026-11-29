use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::application::ports::{ApplicationError, BodyOrderWindow, DocumentHeader, SectionRow};
use crate::application::section_rows;
use crate::domain::{
    ContentHash, Document, DocumentId, DocumentSource, Location, MediaType, NormalizedDocumentHash,
    Section, SectionId,
};

use super::{load_document_row, repository_error};

// ---------------------------------------------------------------------------------------------
// The section tree and the body order as rows (SEC-1).
//
// `document_sections_v1` keeps one row per section in depth-first document order, the numbering
// `section_layout_v2.section_key` uses, with `subtree_end_key` closing its contiguous key range.
// `document_body_order_rows_v1` keeps the body order as `(ord, section_key)` rows.
// `document_header_v1` marks a document as having both, so a document stored before these tables
// existed (no header row) falls back to the trait defaults, which read the document itself.
// ---------------------------------------------------------------------------------------------

/// Replaces the header, the section rows and the body-order rows of `document`. A failed body
/// order writes no order rows: its exact error text goes in the header's `body_order_error`, which
/// stays the source of truth for it.
pub(super) fn store_section_rows(
    transaction: &rusqlite::Transaction<'_>,
    document: &Document,
    normalized_document_hash: &NormalizedDocumentHash,
    body_order: &Result<Vec<SectionId>, ApplicationError>,
) -> Result<(), ApplicationError> {
    for table in [
        "document_header_v1",
        "document_sections_v1",
        "document_body_order_rows_v1",
    ] {
        transaction
            .execute(
                &format!("DELETE FROM {table} WHERE document_id = ?1"),
                params![document.id.0],
            )
            .map_err(repository_error)?;
    }

    let rows = crate::application::section_rows::flatten_document(document);
    let section_count = section_row_count(rows.len())?;
    let root_count = section_row_count(document.root_sections.len())?;
    let body_order_error = match body_order {
        Ok(_) => None,
        Err(ApplicationError::RepositoryFailed(message)) => Some(message.clone()),
        Err(other) => Some(other.to_string()),
    };
    transaction
        .execute(
            "INSERT INTO document_header_v1(
                document_id,
                source,
                title,
                media_type,
                content_hash,
                normalized_document_hash,
                section_count,
                root_count,
                body_order_error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                document.id.0,
                document.source.0,
                document.title,
                document.media_type.0,
                document.content_hash.0,
                normalized_document_hash.0,
                section_count,
                root_count,
                body_order_error,
            ],
        )
        .map_err(repository_error)?;

    {
        let mut statement = transaction
            .prepare_cached(
                "INSERT INTO document_sections_v1(
                    document_id,
                    section_key,
                    section_id,
                    parent_key,
                    level,
                    title,
                    location_json,
                    subtree_end_key,
                    id_hash,
                    doc_hash
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .map_err(repository_error)?;
        let doc_hash = section_row_hash(&document.id.0);
        for row in &rows {
            let location = encode_section_location(&row.location, &row.title);
            statement
                .execute(params![
                    document.id.0,
                    row.section_key,
                    row.id.0,
                    row.parent_key,
                    i64::from(row.level),
                    row.title,
                    location,
                    row.subtree_end_key,
                    section_row_hash(&row.id.0),
                    doc_hash,
                ])
                .map_err(repository_error)?;
        }
    }

    let Ok(order) = body_order else {
        return Ok(());
    };
    let keys_by_id: HashMap<SectionId, i64> = rows
        .iter()
        .map(|row| (row.id.clone(), row.section_key))
        .collect();
    let mut statement = transaction
        .prepare_cached(
            "INSERT INTO document_body_order_rows_v1(document_id, ord, section_key)
             VALUES (?1, ?2, ?3)",
        )
        .map_err(repository_error)?;
    for (ord, section_id) in order.iter().enumerate() {
        let section_key = keys_by_id.get(section_id).ok_or_else(|| {
            ApplicationError::RepositoryFailed(format!(
                "body order of document {} names a section the tree does not hold",
                document.id.0
            ))
        })?;
        statement
            .execute(params![document.id.0, section_row_count(ord)?, section_key,])
            .map_err(repository_error)?;
    }
    Ok(())
}

/// `count` as the `INTEGER` the section-row tables store, or an error when it does not fit.
fn section_row_count(count: usize) -> Result<i64, ApplicationError> {
    i64::try_from(count).map_err(|_| {
        ApplicationError::RepositoryFailed("document has too many sections for the store".into())
    })
}

/// `limit` as a `LIMIT` value: clamped, so an unlimited request stays unlimited.
fn section_row_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// `value` as a `usize`, or an error when it does not fit.
pub(super) fn section_row_usize(value: i64, field: &str) -> Result<usize, ApplicationError> {
    usize::try_from(value).map_err(|_| {
        ApplicationError::RepositoryFailed(format!(
            "stored {field} value {value} is outside the usize range"
        ))
    })
}

// ---------------------------------------------------------------------------------------------
// The compact section row (SEC-3c).
//
// The location is a positional blob instead of the verbatim `StoredLocation` JSON: one flag byte
// says which optional fields are present, then the fields follow in a fixed order, strings as a
// varint length and their UTF-8 bytes, numbers as varints. A path that is exactly `[title]` is not
// written at all — in 宋史 403 of 543 rows repeat their long title in the path — and the decoder
// rebuilds it from the title. The section id is kept in full (it is an output value); the id and
// parent lookups index 64-bit hashes of the document id and the section id instead of the 71-byte
// document id and the 261-byte average section id, which is what made the two indexes larger than
// the rows they served. The full ids are still compared after the lookup, so a collision answers
// nothing wrong.
// ---------------------------------------------------------------------------------------------

/// The flag byte of an encoded [`Location`]: one bit per optional field, plus the bit that says
/// `section_path` is the title in a one-element path and was not written.
const LOCATION_FLAG_PAGE: u8 = 1 << 0;
const LOCATION_FLAG_CHAPTER: u8 = 1 << 1;
const LOCATION_FLAG_ANCHOR: u8 = 1 << 2;
const LOCATION_FLAG_PARAGRAPH: u8 = 1 << 3;
const LOCATION_FLAG_CHAR_START: u8 = 1 << 4;
const LOCATION_FLAG_CHAR_END: u8 = 1 << 5;
const LOCATION_FLAG_NATIVE_LOCATION: u8 = 1 << 6;
const LOCATION_FLAG_SECTION_PATH_IS_TITLE: u8 = 1 << 7;

/// The stored bytes of one section location: the flag byte and the fields it names, in the fixed
/// order [`decode_section_location`] reads them.
fn encode_section_location(location: &Location, title: &str) -> Vec<u8> {
    let path_is_title = location.section_path.len() == 1 && location.section_path[0] == title;
    let mut flags = 0u8;
    if location.page.is_some() {
        flags |= LOCATION_FLAG_PAGE;
    }
    if location.chapter.is_some() {
        flags |= LOCATION_FLAG_CHAPTER;
    }
    if location.anchor.is_some() {
        flags |= LOCATION_FLAG_ANCHOR;
    }
    if location.paragraph.is_some() {
        flags |= LOCATION_FLAG_PARAGRAPH;
    }
    if location.char_start.is_some() {
        flags |= LOCATION_FLAG_CHAR_START;
    }
    if location.char_end.is_some() {
        flags |= LOCATION_FLAG_CHAR_END;
    }
    if location.native_location.is_some() {
        flags |= LOCATION_FLAG_NATIVE_LOCATION;
    }
    if path_is_title {
        flags |= LOCATION_FLAG_SECTION_PATH_IS_TITLE;
    }
    let mut stored = vec![flags];
    if let Some(page) = location.page {
        put_varint(&mut stored, u64::from(page));
    }
    if let Some(chapter) = &location.chapter {
        put_section_string(&mut stored, chapter);
    }
    if !path_is_title {
        put_varint(&mut stored, location.section_path.len() as u64);
        for segment in &location.section_path {
            put_section_string(&mut stored, segment);
        }
    }
    if let Some(anchor) = &location.anchor {
        put_section_string(&mut stored, anchor);
    }
    if let Some(paragraph) = location.paragraph {
        put_varint(&mut stored, u64::from(paragraph));
    }
    if let Some(char_start) = location.char_start {
        put_varint(&mut stored, char_start as u64);
    }
    if let Some(char_end) = location.char_end {
        put_varint(&mut stored, char_end as u64);
    }
    if let Some(native_location) = &location.native_location {
        put_section_string(&mut stored, native_location);
    }
    stored
}

/// The exact [`Location`] a stored section location blob holds. `title` is the row's decoded title,
/// which rebuilds a `section_path` the encoder found equal to `[title]`.
fn decode_section_location(stored: &[u8], title: &str) -> Result<Location, ApplicationError> {
    let mut reader = SectionBytes::new(stored);
    let flags = reader.byte()?;
    let page = if flags & LOCATION_FLAG_PAGE != 0 {
        Some(reader.u32()?)
    } else {
        None
    };
    let chapter = if flags & LOCATION_FLAG_CHAPTER != 0 {
        Some(reader.string()?)
    } else {
        None
    };
    let section_path = if flags & LOCATION_FLAG_SECTION_PATH_IS_TITLE != 0 {
        vec![title.to_string()]
    } else {
        let count = reader.usize()?;
        let mut path = Vec::with_capacity(count.min(reader.remaining()));
        for _ in 0..count {
            path.push(reader.string()?);
        }
        path
    };
    let anchor = if flags & LOCATION_FLAG_ANCHOR != 0 {
        Some(reader.string()?)
    } else {
        None
    };
    let paragraph = if flags & LOCATION_FLAG_PARAGRAPH != 0 {
        Some(reader.u32()?)
    } else {
        None
    };
    let char_start = if flags & LOCATION_FLAG_CHAR_START != 0 {
        Some(reader.usize()?)
    } else {
        None
    };
    let char_end = if flags & LOCATION_FLAG_CHAR_END != 0 {
        Some(reader.usize()?)
    } else {
        None
    };
    let native_location = if flags & LOCATION_FLAG_NATIVE_LOCATION != 0 {
        Some(reader.string()?)
    } else {
        None
    };
    if reader.remaining() != 0 {
        return Err(section_row_error(&format!(
            "its location has {} trailing bytes",
            reader.remaining()
        )));
    }
    Ok(Location {
        page,
        chapter,
        section_path,
        anchor,
        paragraph,
        char_start,
        char_end,
        native_location,
    })
}

/// Appends `value` as an unsigned LEB128 varint.
fn put_varint(stored: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            stored.push(byte);
            return;
        }
        stored.push(byte | 0x80);
    }
}

/// Appends one string as its varint byte length and its UTF-8 bytes.
fn put_section_string(stored: &mut Vec<u8>, value: &str) {
    put_varint(stored, value.len() as u64);
    stored.extend_from_slice(value.as_bytes());
}

/// A cursor over one stored section location blob. Every read is bounds-checked and reports a
/// corrupt row instead of panicking.
struct SectionBytes<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> SectionBytes<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }

    fn byte(&mut self) -> Result<u8, ApplicationError> {
        let byte = self
            .bytes
            .get(self.position)
            .copied()
            .ok_or_else(|| section_row_error("its location ends early"))?;
        self.position += 1;
        Ok(byte)
    }

    fn varint(&mut self) -> Result<u64, ApplicationError> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let part = u64::from(byte & 0x7f);
            if shift == 63 && part > 1 {
                return Err(section_row_error("its location holds an oversized number"));
            }
            value |= part << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(section_row_error("its location holds an oversized number"))
    }

    fn usize(&mut self) -> Result<usize, ApplicationError> {
        usize::try_from(self.varint()?)
            .map_err(|_| section_row_error("its location holds a number outside the usize range"))
    }

    fn u32(&mut self) -> Result<u32, ApplicationError> {
        u32::try_from(self.varint()?)
            .map_err(|_| section_row_error("its location holds a number outside the u32 range"))
    }

    fn string(&mut self) -> Result<String, ApplicationError> {
        let length = self.usize()?;
        let end = self
            .position
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| section_row_error("its location ends inside a string"))?;
        let value =
            String::from_utf8(self.bytes[self.position..end].to_vec()).map_err(|error| {
                section_row_error(&format!("its location holds invalid UTF-8: {error}"))
            })?;
        self.position = end;
        Ok(value)
    }
}

/// The error of a section row that cannot be decoded: the row needs a reopen, but the message says
/// what is broken first.
fn section_row_error(reason: &str) -> ApplicationError {
    ApplicationError::RepositoryFailed(format!("stored section row cannot be read: {reason}"))
}

/// FNV-1a (64-bit) of a section id or a document id, as the `INTEGER` the section indexes store.
/// A stable hash written into the row: `std`'s `DefaultHasher` is not a persisted contract.
pub(super) fn section_row_hash(value: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as i64
}

/// Whether `document_id` has a `document_header_v1` row, i.e. was saved with section rows.
pub(super) fn document_has_section_rows(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<bool, ApplicationError> {
    connection
        .query_row(
            "SELECT 1 FROM document_header_v1 WHERE document_id = ?1",
            params![&document_id.0],
            |_row| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(repository_error)
}

/// The columns every section-row read selects, in `StoredSectionRow::read` order.
const SECTION_ROW_COLUMNS: &str =
    "section_key, section_id, parent_key, level, title, location_json, subtree_end_key";

/// One `document_sections_v1` row, with its location still as the stored blob.
struct StoredSectionRow {
    section_key: i64,
    section_id: String,
    parent_key: Option<i64>,
    level: i64,
    title: String,
    location: Vec<u8>,
    subtree_end_key: i64,
}

impl StoredSectionRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            section_key: row.get(0)?,
            section_id: row.get(1)?,
            parent_key: row.get(2)?,
            level: row.get(3)?,
            title: row.get(4)?,
            location: row.get(5)?,
            subtree_end_key: row.get(6)?,
        })
    }

    fn into_section_row(self) -> Result<SectionRow, ApplicationError> {
        let title = self.title;
        let location = decode_section_location(&self.location, &title)?;
        Ok(SectionRow {
            section_key: self.section_key,
            id: SectionId(self.section_id),
            parent_key: self.parent_key,
            level: u8::try_from(self.level).map_err(|_| {
                ApplicationError::RepositoryFailed(format!(
                    "stored section {} has level {} out of the u8 range",
                    self.section_key, self.level
                ))
            })?,
            title,
            location,
            subtree_end_key: self.subtree_end_key,
        })
    }
}

/// One `document_header_v1` row.
pub(super) fn load_document_header(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Option<DocumentHeader>, ApplicationError> {
    let row = connection
        .query_row(
            "SELECT document_id, source, title, media_type, content_hash,
                    normalized_document_hash, section_count, root_count
               FROM document_header_v1 WHERE document_id = ?1",
            params![&document_id.0],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )
        .optional()
        .map_err(repository_error)?;
    let Some((id, source, title, media_type, content_hash, hash, section_count, root_count)) = row
    else {
        return Ok(None);
    };
    Ok(Some(DocumentHeader {
        id: DocumentId(id),
        source: DocumentSource(source),
        title,
        media_type: MediaType(media_type),
        content_hash: ContentHash(content_hash),
        normalized_document_hash: hash.map(NormalizedDocumentHash),
        section_count: section_row_usize(section_count, "section_count")?,
        root_count: section_row_usize(root_count, "root_count")?,
    }))
}

/// One `document_sections_v1` row, by section id.
///
/// The id is not an index key any more: the 261-byte average id made the `(document_id, section_id)`
/// index 315,392 B for 543 rows. The row carries 64-bit hashes of the document id and the section id
/// and the index is `(doc_hash, id_hash)`; the bucket is read and the full id compared, so a
/// collision (or two ids that hash alike) still answers the exact row and never a wrong one.
pub(super) fn load_section_row_by_id(
    connection: &Connection,
    document_id: &DocumentId,
    section_id: &SectionId,
) -> Result<Option<SectionRow>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT {SECTION_ROW_COLUMNS} FROM document_sections_v1
              WHERE doc_hash = ?1 AND id_hash = ?2"
        ))
        .map_err(repository_error)?;
    let mut rows = statement
        .query(params![
            section_row_hash(&document_id.0),
            section_row_hash(&section_id.0)
        ])
        .map_err(repository_error)?;
    while let Some(row) = rows.next().map_err(repository_error)? {
        let stored = StoredSectionRow::read(row).map_err(repository_error)?;
        if stored.section_id == section_id.0 {
            return stored.into_section_row().map(Some);
        }
    }
    Ok(None)
}

/// One `document_sections_v1` row, by section key.
pub(super) fn load_section_row_by_key(
    connection: &Connection,
    document_id: &DocumentId,
    section_key: i64,
) -> Result<Option<SectionRow>, ApplicationError> {
    let row = connection
        .query_row(
            &format!(
                "SELECT {SECTION_ROW_COLUMNS} FROM document_sections_v1
                  WHERE document_id = ?1 AND section_key = ?2"
            ),
            params![&document_id.0, section_key],
            StoredSectionRow::read,
        )
        .optional()
        .map_err(repository_error)?;
    row.map(StoredSectionRow::into_section_row).transpose()
}

/// The rows whose keys are in `[from_key, to_key_inclusive]`, in ascending key order.
pub(super) fn load_section_rows_in_range(
    connection: &Connection,
    document_id: &DocumentId,
    from_key: i64,
    to_key_inclusive: i64,
    limit: usize,
) -> Result<Vec<SectionRow>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT {SECTION_ROW_COLUMNS} FROM document_sections_v1
              WHERE document_id = ?1 AND section_key BETWEEN ?2 AND ?3
              ORDER BY section_key LIMIT ?4"
        ))
        .map_err(repository_error)?;
    let rows = statement
        .query_map(
            params![
                &document_id.0,
                from_key,
                to_key_inclusive,
                section_row_limit(limit)
            ],
            StoredSectionRow::read,
        )
        .map_err(repository_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(repository_error)?;
    rows.into_iter()
        .map(StoredSectionRow::into_section_row)
        .collect()
}

/// The children of `parent_key` (the roots when it is `None`), in ascending key order.
pub(super) fn load_section_children(
    connection: &Connection,
    document_id: &DocumentId,
    parent_key: Option<i64>,
    limit: usize,
) -> Result<Vec<SectionRow>, ApplicationError> {
    // Two statements, so the `(doc_hash, parent_key, section_key)` index answers both the root
    // question and the child question without scanning the document's sections. The `document_id`
    // term is the exact check a hash collision would need; the index still seeks by `doc_hash`.
    let mut statement = match parent_key {
        None => connection
            .prepare_cached(&format!(
                "SELECT {SECTION_ROW_COLUMNS} FROM document_sections_v1
                  WHERE doc_hash = ?1 AND document_id = ?2 AND parent_key IS NULL
                  ORDER BY section_key LIMIT ?3"
            ))
            .map_err(repository_error)?,
        Some(_) => connection
            .prepare_cached(&format!(
                "SELECT {SECTION_ROW_COLUMNS} FROM document_sections_v1
                  WHERE doc_hash = ?1 AND document_id = ?2 AND parent_key = ?3
                  ORDER BY section_key LIMIT ?4"
            ))
            .map_err(repository_error)?,
    };
    let rows = match parent_key {
        None => statement.query_map(
            params![
                section_row_hash(&document_id.0),
                &document_id.0,
                section_row_limit(limit)
            ],
            StoredSectionRow::read,
        ),
        Some(parent_key) => statement.query_map(
            params![
                section_row_hash(&document_id.0),
                &document_id.0,
                parent_key,
                section_row_limit(limit)
            ],
            StoredSectionRow::read,
        ),
    }
    .map_err(repository_error)?
    .collect::<Result<Vec<_>, _>>()
    .map_err(repository_error)?;
    rows.into_iter()
        .map(StoredSectionRow::into_section_row)
        .collect()
}

/// The ancestors of `section_key`, root first, one indexed row read per level.
pub(super) fn load_section_ancestors(
    connection: &Connection,
    document_id: &DocumentId,
    section_key: i64,
) -> Result<Vec<SectionRow>, ApplicationError> {
    let mut ancestors = Vec::new();
    let mut current = load_section_row_by_key(connection, document_id, section_key)?
        .and_then(|row| row.parent_key);
    while let Some(key) = current {
        let Some(row) = load_section_row_by_key(connection, document_id, key)? else {
            break;
        };
        current = row.parent_key;
        ancestors.push(row);
    }
    ancestors.reverse();
    Ok(ancestors)
}

/// Every `document_sections_v1` row of `document_id`, in depth-first key order.
fn load_all_section_rows(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Vec<SectionRow>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT {SECTION_ROW_COLUMNS} FROM document_sections_v1
              WHERE document_id = ?1 ORDER BY section_key"
        ))
        .map_err(repository_error)?;
    let rows = statement
        .query_map(params![&document_id.0], StoredSectionRow::read)
        .map_err(repository_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(repository_error)?;
    rows.into_iter()
        .map(StoredSectionRow::into_section_row)
        .collect()
}

/// The section tree rebuilt from `document_sections_v1`, nested by the stored depth-first keys.
/// A row whose marker says the tree is in the rows but whose header count disagrees with those rows
/// is stale: it is never returned as an empty book.
pub(super) fn load_section_tree(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Vec<Section>, ApplicationError> {
    let rows = load_all_section_rows(connection, document_id)?;
    if let Some(header) = load_document_header(connection, document_id)?
        && header.section_count != rows.len()
    {
        return Err(ApplicationError::StaleDocument(format!(
            "persisted document {} keeps {} section rows but its header says {}; explicit source reopen required",
            document_id.0,
            rows.len(),
            header.section_count
        )));
    }
    let Some(last) = rows.last() else {
        return Ok(Vec::new());
    };
    Ok(build_section_children(&rows, 0, last.section_key, None))
}

/// The children of the node at `start`, up to `end_key`, from the flat depth-first rows.
fn build_section_children(
    rows: &[SectionRow],
    start: usize,
    end_key: i64,
    parent_id: Option<&SectionId>,
) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut index = start;
    while index < rows.len() && rows[index].section_key <= end_key {
        let row = &rows[index];
        let id = row.id.clone();
        let children = build_section_children(rows, index + 1, row.subtree_end_key, Some(&id));
        sections.push(Section {
            id,
            parent_id: parent_id.cloned(),
            title: row.title.clone(),
            level: row.level,
            content: String::new(),
            location: row.location.clone(),
            children,
        });
        // The subtree of `row` is the contiguous key range `[section_key, subtree_end_key]`, so the
        // next sibling starts just past it. `max` keeps a malformed key from looping forever.
        index = usize::try_from(row.subtree_end_key)
            .ok()
            .map_or(rows.len(), |key| key.saturating_add(1))
            .max(index + 1);
    }
    sections
}

/// The body-order window around `section_key`, or `None` when the section is not in the body order.
pub(super) fn load_body_order_window(
    connection: &Connection,
    document_id: &DocumentId,
    section_key: i64,
    before: usize,
    after: usize,
) -> Result<Option<BodyOrderWindow>, ApplicationError> {
    let ord = connection
        .query_row(
            "SELECT ord FROM document_body_order_rows_v1 WHERE document_id = ?1 AND section_key = ?2",
            params![&document_id.0, section_key],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(repository_error)?;
    let Some(ord) = ord else {
        return Ok(None);
    };
    let ord = section_row_usize(ord, "body order position")?;
    let Some(len) = load_body_order_len(connection, document_id)? else {
        return Ok(None);
    };
    let start = ord.saturating_sub(before);
    let end = ord.saturating_add(after).min(len.saturating_sub(1));
    let mut statement = connection
        .prepare_cached(
            "SELECT ord, section_key FROM document_body_order_rows_v1
              WHERE document_id = ?1 AND ord BETWEEN ?2 AND ?3
              ORDER BY ord",
        )
        .map_err(repository_error)?;
    let window = statement
        .query_map(
            params![
                &document_id.0,
                section_row_count(start)?,
                section_row_count(end)?
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .map_err(repository_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(repository_error)?
        .into_iter()
        .map(|(ord, key)| Ok((section_row_usize(ord, "body order position")?, key)))
        .collect::<Result<Vec<_>, ApplicationError>>()?;
    Ok(Some(BodyOrderWindow { ord, len, window }))
}

/// The `section_key` at body-order position `ord`.
/// The body-order position of one section: one `(document_id, section_key)` unique-index read.
pub(super) fn load_body_order_position(
    connection: &Connection,
    document_id: &DocumentId,
    section_key: i64,
) -> Result<Option<usize>, ApplicationError> {
    let ord = connection
        .query_row(
            "SELECT ord FROM document_body_order_rows_v1 WHERE document_id = ?1 AND section_key = ?2",
            params![&document_id.0, section_key],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(repository_error)?;
    ord.map(|ord| section_row_usize(ord, "ord")).transpose()
}

pub(super) fn load_body_order_at(
    connection: &Connection,
    document_id: &DocumentId,
    ord: usize,
) -> Result<Option<i64>, ApplicationError> {
    connection
        .query_row(
            "SELECT section_key FROM document_body_order_rows_v1 WHERE document_id = ?1 AND ord = ?2",
            params![&document_id.0, section_row_count(ord)?],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(repository_error)
}

/// The body-order length from the header: the stored count, the failed-order text, and whether
/// any order row exists. A readable stored body order holds every section exactly once, so the
/// header's `section_count` is its length; the `EXISTS` probe keeps the no-rows case answering 0
/// exactly as the old count did, without walking the order.
pub(super) const BODY_ORDER_LEN_FROM_HEADER_SQL: &str = "SELECT section_count, body_order_error,
            EXISTS(SELECT 1 FROM document_body_order_rows_v1 WHERE document_id = ?1)
       FROM document_header_v1 WHERE document_id = ?1";

/// The number of rows in the document's body order.
///
/// A document saved with a header answers from `document_header_v1.section_count` when its body
/// order is readable (`body_order_error` is NULL and at least one order row exists): the body
/// order is a permutation of every section, so the stored count is its length and this is one
/// header row plus one index probe, not a `COUNT(*)` over every order row. A failed order, a
/// document with no order rows, and a pre-header document fall back to the count, so their
/// answers and errors are unchanged.
pub(super) fn load_body_order_len(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Option<usize>, ApplicationError> {
    let header = connection
        .query_row(
            BODY_ORDER_LEN_FROM_HEADER_SQL,
            params![&document_id.0],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()
        .map_err(repository_error)?;
    if let Some((section_count, error, has_row)) = header
        && error.is_none()
        && has_row
    {
        return section_row_usize(section_count, "section_count").map(Some);
    }
    let len = connection
        .query_row(
            "SELECT COUNT(*) FROM document_body_order_rows_v1 WHERE document_id = ?1",
            params![&document_id.0],
            |row| row.get::<_, i64>(0),
        )
        .map_err(repository_error)?;
    section_row_usize(len, "body order length").map(Some)
}

/// The exact error text a failed body order stored in `document_header_v1`, or `None`.
fn load_body_order_error(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Option<String>, ApplicationError> {
    connection
        .query_row(
            "SELECT body_order_error FROM document_header_v1 WHERE document_id = ?1",
            params![&document_id.0],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(repository_error)
        .map(|value| value.flatten())
}

/// The body order as section ids, from the `(ord, section_key)` rows joined to the section rows.
fn load_body_order_ids(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Vec<SectionId>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(
            "SELECT sections.section_id
               FROM document_body_order_rows_v1 AS order_rows
               JOIN document_sections_v1 AS sections
                 ON sections.document_id = order_rows.document_id
                AND sections.section_key = order_rows.section_key
              WHERE order_rows.document_id = ?1
              ORDER BY order_rows.ord",
        )
        .map_err(repository_error)?;
    let rows = statement
        .query_map(params![&document_id.0], |row| row.get::<_, String>(0))
        .map_err(repository_error)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map(|ids| ids.into_iter().map(SectionId).collect())
        .map_err(repository_error)
}

/// The body order as depth-first section keys, from the `(ord, section_key)` rows: one sequential
/// index scan, no join to the section table.
fn load_body_order_keys(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Vec<i64>, ApplicationError> {
    let mut statement = connection
        .prepare_cached(
            "SELECT section_key FROM document_body_order_rows_v1
              WHERE document_id = ?1 ORDER BY ord",
        )
        .map_err(repository_error)?;
    let rows = statement
        .query_map(params![&document_id.0], |row| row.get::<_, i64>(0))
        .map_err(repository_error)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(repository_error)
}

/// [`stored_or_computed_body_order`] as section keys instead of section ids. A document without
/// section rows computes the order from its stored document and flattens it in memory.
pub(super) fn stored_or_computed_body_order_keys(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Option<Result<Vec<i64>, ApplicationError>>, ApplicationError> {
    if document_has_section_rows(connection, document_id)? {
        if let Some(error) = load_body_order_error(connection, document_id)? {
            return Ok(Some(Err(ApplicationError::RepositoryFailed(error))));
        }
        return Ok(Some(Ok(load_body_order_keys(connection, document_id)?)));
    }
    let Some((document, _)) = load_document_row(connection, document_id, false, false)? else {
        return Ok(None);
    };
    Ok(Some(crate::application::body_order_ids(&document).map(
        |order| section_rows::body_order_keys(&document, &order),
    )))
}

/// The stored body order of `document_id`: the header's `body_order_error` when the order failed,
/// otherwise the section ids in `document_body_order_rows_v1`. A document saved before the rows
/// existed (no header row) has its order computed from the stored document. `Ok(None)` when the
/// document is unknown.
pub(super) fn stored_or_computed_body_order(
    connection: &Connection,
    document_id: &DocumentId,
) -> Result<Option<Result<Vec<SectionId>, ApplicationError>>, ApplicationError> {
    if document_has_section_rows(connection, document_id)? {
        if let Some(error) = load_body_order_error(connection, document_id)? {
            return Ok(Some(Err(ApplicationError::RepositoryFailed(error))));
        }
        return Ok(Some(Ok(load_body_order_ids(connection, document_id)?)));
    }
    // A document saved before the section rows existed: compute the order from the full document.
    // The read path never writes, so the next save stores it.
    let Some((document, _)) = load_document_row(connection, document_id, false, false)? else {
        return Ok(None);
    };
    Ok(Some(crate::application::body_order_ids(&document)))
}

/// The body-order window around `section_key` for a document without body-order rows: the same
/// computation the trait default performs.
pub(super) fn body_order_window_from_document(
    connection: &Connection,
    document_id: &DocumentId,
    section_key: i64,
    before: usize,
    after: usize,
) -> Result<Option<BodyOrderWindow>, ApplicationError> {
    let Some(order) = stored_or_computed_body_order(connection, document_id)? else {
        return Ok(None);
    };
    let order = order?;
    Ok(
        load_document_row(connection, document_id, false, false)?.and_then(|(document, _)| {
            section_rows::body_order_window(&document, &order, section_key, before, after)
        }),
    )
}
