use rusqlite::{Connection, OptionalExtension, params};

use crate::application::ports::ApplicationError;

use super::{repository_error, text_unit_index_error};

/// Whether this database has `table`. A repository opened on its own never creates the text-unit
/// tables, so their absence means the section text is not stored.
pub(super) fn has_table(connection: &Connection, table: &str) -> Result<bool, ApplicationError> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(()),
        )
        .optional()
        .map(|found| found.is_some())
        .map_err(repository_error)
}

pub(super) fn ensure_normalized_document_hash_column(
    connection: &Connection,
) -> Result<(), ApplicationError> {
    let has_column = {
        let mut statement = connection
            .prepare("PRAGMA table_info(documents)")
            .map_err(repository_error)?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(repository_error)?;
        let mut has_column = false;
        for column in columns {
            if column.map_err(repository_error)? == "normalized_document_hash" {
                has_column = true;
            }
        }
        has_column
    };
    if !has_column {
        connection
            .execute_batch("ALTER TABLE documents ADD COLUMN normalized_document_hash TEXT")
            .map_err(repository_error)?;
    }
    Ok(())
}

/// Recreates `document_body_order_rows_v1` as a `WITHOUT ROWID` table when it still has the old
/// rowid shape.
///
/// The primary key `(document_id, ord)` carries `section_key`, and the `(document_id, section_key)`
/// index carries the primary key, so `body_order_at` and `body_order_position` are both answered
/// from an index without a table lookup. The old rowid table needed a table page per point query.
/// Dropping it is a one-time shape migration; the store-version bump re-ingests every book into the
/// new shape, so no row is lost.
pub(super) fn ensure_body_order_rows_shape(
    connection: &Connection,
) -> Result<(), ApplicationError> {
    let sql = connection
        .query_row(
            "SELECT sql FROM sqlite_master
              WHERE type = 'table' AND name = 'document_body_order_rows_v1'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(repository_error)?
        .flatten();
    if sql.is_some_and(|sql| !sql.to_ascii_uppercase().contains("WITHOUT ROWID")) {
        connection
            .execute_batch(
                "DROP TABLE document_body_order_rows_v1;
                 CREATE TABLE document_body_order_rows_v1 (
                    document_id TEXT NOT NULL,
                    ord INTEGER NOT NULL,
                    section_key INTEGER NOT NULL,
                    PRIMARY KEY(document_id, ord)
                 ) WITHOUT ROWID;
                 CREATE UNIQUE INDEX IF NOT EXISTS idx_document_body_order_rows_v1_key
                    ON document_body_order_rows_v1(document_id, section_key);",
            )
            .map_err(repository_error)?;
    }
    Ok(())
}

/// Drops and recreates a `document_sections_v1` written before the compact location (SEC-3c): the
/// old shape has no `doc_hash` column and its `location_json` is the old verbatim JSON text. The
/// store-version bump makes every document re-ingest once, so no row of the old shape is read; the
/// header that remains makes a stale document an explicit `StaleDocument`, never an empty book.
pub(super) fn ensure_section_rows_shape(connection: &Connection) -> Result<(), ApplicationError> {
    let has_doc_hash = {
        let mut statement = connection
            .prepare("PRAGMA table_info(document_sections_v1)")
            .map_err(repository_error)?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(repository_error)?;
        let mut has_doc_hash = false;
        for column in columns {
            if column.map_err(repository_error)? == "doc_hash" {
                has_doc_hash = true;
            }
        }
        has_doc_hash
    };
    if !has_doc_hash {
        connection
            .execute_batch(
                "DROP TABLE IF EXISTS document_sections_v1;
                 CREATE TABLE document_sections_v1 (
                    document_id TEXT NOT NULL,
                    section_key INTEGER NOT NULL,
                    section_id TEXT NOT NULL,
                    parent_key INTEGER,
                    level INTEGER NOT NULL,
                    title TEXT NOT NULL,
                    location_json BLOB NOT NULL,
                    subtree_end_key INTEGER NOT NULL,
                    id_hash INTEGER NOT NULL,
                    doc_hash INTEGER NOT NULL,
                    UNIQUE(document_id, section_key)
                 );
                 CREATE INDEX IF NOT EXISTS idx_document_sections_v1_id
                    ON document_sections_v1(doc_hash, id_hash);
                 CREATE INDEX IF NOT EXISTS idx_document_sections_v1_parent
                    ON document_sections_v1(doc_hash, parent_key, section_key);",
            )
            .map_err(repository_error)?;
    }
    Ok(())
}

/// Adds the nullable `body_order_error` column to a `document_header_v1` written before the body
/// order stopped living in its own table. The header row is where a failed body order is kept now:
/// one string next to the section rows it failed to order, read with the header's one row.
pub(super) fn ensure_body_order_error_column(
    connection: &Connection,
) -> Result<(), ApplicationError> {
    let has_column = {
        let mut statement = connection
            .prepare("PRAGMA table_info(document_header_v1)")
            .map_err(repository_error)?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(repository_error)?;
        let mut has_column = false;
        for column in columns {
            if column.map_err(repository_error)? == "body_order_error" {
                has_column = true;
            }
        }
        has_column
    };
    if !has_column {
        connection
            .execute_batch("ALTER TABLE document_header_v1 ADD COLUMN body_order_error TEXT")
            .map_err(repository_error)?;
    }
    Ok(())
}

/// Drops the two section layout tables when they were written by a store version before LAYOUT-1,
/// so the `CREATE TABLE IF NOT EXISTS` that follows builds the compact shape.
///
/// Adds the two additive metadata columns handle remapping needs to an existing
/// `text_unit_documents_v2`. They are nullable on purpose: pre-feature rows mean "unknown ingest",
/// and the first handle read repairs them through the ordinary open pipeline. Old binaries use
/// explicit column lists everywhere, so they ignore both columns safely on rollback.
pub(super) fn ensure_handle_identity_columns(
    connection: &Connection,
) -> Result<(), ApplicationError> {
    let mut statement = connection
        .prepare("PRAGMA table_info(text_unit_documents_v2)")
        .map_err(text_unit_index_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(text_unit_index_error)?;
    let mut has_ingest = false;
    let mut has_checksum = false;
    for column in columns {
        match column.map_err(text_unit_index_error)?.as_str() {
            "ingest_fingerprint" => has_ingest = true,
            "handle_checksum" => has_checksum = true,
            _ => {}
        }
    }
    if !has_ingest {
        connection
            .execute_batch("ALTER TABLE text_unit_documents_v2 ADD COLUMN ingest_fingerprint TEXT")
            .map_err(text_unit_index_error)?;
    }
    if !has_checksum {
        connection
            .execute_batch("ALTER TABLE text_unit_documents_v2 ADD COLUMN handle_checksum TEXT")
            .map_err(text_unit_index_error)?;
    }
    Ok(())
}

/// The test is the `id_hash` column: v11's `section_layout_v2` has no such column and its coverages
/// are JSON. Dropping is idempotent, and the bump of `TEXT_UNIT_STORE_VERSION` in the same open makes
/// every document stored by the previous version re-ingest on its next open, so nothing is read from
/// the dropped rows.
pub(super) fn drop_section_layout_of_another_shape(
    connection: &Connection,
) -> Result<(), ApplicationError> {
    let has_layout = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'section_layout_v2'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(text_unit_index_error)?
        .is_some();
    if !has_layout {
        return Ok(());
    }
    let current = {
        let mut statement = connection
            .prepare("PRAGMA table_info(section_layout_v2)")
            .map_err(text_unit_index_error)?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(text_unit_index_error)?;
        let mut current = false;
        for column in columns {
            if column.map_err(text_unit_index_error)? == "id_hash" {
                current = true;
            }
        }
        current
    };
    if current {
        return Ok(());
    }
    connection
        .execute_batch(
            "DROP TABLE IF EXISTS section_layout_chunk_v2;
             DROP TABLE IF EXISTS section_layout_v2;",
        )
        .map_err(text_unit_index_error)?;
    Ok(())
}

/// The v5 search index kept its own FTS tables. Search now scans the stored section text, so they are
/// dropped, and the file is vacuumed once to give their space back.
pub(super) fn drop_legacy_lexical_search_tables(
    connection: &Connection,
) -> Result<(), ApplicationError> {
    let legacy_tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table' AND name LIKE 'lexical!_search!_%' ESCAPE '!'",
            [],
            |row| row.get(0),
        )
        .map_err(text_unit_index_error)?;
    if legacy_tables == 0 {
        return Ok(());
    }
    connection
        .execute_batch(
            "DROP TABLE IF EXISTS lexical_search_fts_v5;
             DROP TABLE IF EXISTS lexical_search_candidates_v5;
             DROP TABLE IF EXISTS lexical_search_documents_v5;
             DROP TABLE IF EXISTS lexical_search_units_v2;
             DROP TABLE IF EXISTS lexical_search_documents_v2;
             DROP TABLE IF EXISTS lexical_search_meta;",
        )
        .map_err(text_unit_index_error)?;
    // Reclaim the space the dropped tables held. A failure here is harmless: the tables are gone and
    // the file merely keeps its size.
    let _ = connection.execute_batch("VACUUM");
    Ok(())
}
