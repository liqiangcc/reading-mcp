//! #232 O2: the exact strings a PDF owes a reader and a search query.
//!
//! Two shapes of one problem. pdfTeX writes the side bearing of a decimal point and of a minus
//! as a large negative `TJ` adjustment, so `0.5%` and `10−12` used to reach the reader as
//! `0 . 5%` and `10 − 12` and an exact match for either failed. And a font whose `/Differences`
//! names a ligature glyph decodes it to U+FB00–U+FB06, so a CFF Computer Modern `ffi` was stored
//! as U+FB03 and no query for the word found the line.

use super::keyed_index;
use keyed_index::KeyedTextUnitIndex;

use std::sync::Arc;

use lopdf::content::{Content, Operation};
use lopdf::{Document as PdfDocument, Object, Stream, StringFormat, dictionary};
use reading_mcp::application::get_text_units::RequestedTextUnitKind;
use reading_mcp::application::open_document::{OpenDocumentCommand, OpenDocumentUseCase};
use reading_mcp::application::ports::{
    DocumentRepository, RetrievalOptions, SearchIndex, TextUnitIndex,
};
use reading_mcp::application::read_reading::{ReadReadingCommand, ReadReadingUseCase};
use reading_mcp::application::search_document::{SearchDocumentCommand, SearchDocumentUseCase};
use reading_mcp::application::short_handle::{DocumentHandle, handle_checksum};
use reading_mcp::domain::{Document, DocumentSource};
use reading_mcp::infrastructure::{InMemoryDocumentRepository, InMemorySearchIndex};
use reading_mcp::parsing::ParserRouter;
use reading_mcp::retrieval::{FileRetriever, LocalFileSourcePolicy};
use tempfile::tempdir;

struct Opened {
    repository: Arc<dyn DocumentRepository>,
    units: Arc<dyn TextUnitIndex>,
    document: Arc<Document>,
    handle: DocumentHandle,
}

/// Opens one PDF from `directory` through the application's own open path, and stores its text
/// units, so `read` and `search` see exactly what a client would.
async fn open(directory: &std::path::Path, name: &str) -> Opened {
    let path = directory.join(name);
    let repository = Arc::new(InMemoryDocumentRepository::default());
    let index = Arc::new(InMemorySearchIndex::default());
    let opened = OpenDocumentUseCase::new(
        Arc::new(LocalFileSourcePolicy::allow_roots([directory])),
        Arc::new(FileRetriever),
        Arc::new(ParserRouter::phase4()),
        repository.clone(),
        index,
    )
    .execute(OpenDocumentCommand {
        source: DocumentSource(path.to_string_lossy().into_owned()),
        options: RetrievalOptions::default(),
    })
    .await
    .expect("the PDF opens");

    let keyed = Arc::new(KeyedTextUnitIndex::default());
    let document = repository
        .get(&opened.document_id)
        .await
        .expect("stored document")
        .expect("the opened document is stored");
    keyed.store(&document).await;
    let handle = DocumentHandle {
        doc_key: keyed
            .document_key(&document.id)
            .await
            .expect("document key")
            .expect("stored document"),
        checksum: handle_checksum(
            &document.id,
            &document.normalized_document_hash(),
            &document.media_type,
        ),
    };
    Opened {
        repository,
        units: keyed,
        document,
        handle,
    }
}

/// The whole document's text, following `next` to the end with a bound so a broken walk fails
/// the test instead of hanging.
async fn read_all(opened: &Opened) -> String {
    let mut text = String::new();
    let mut cursor = Some(opened.handle.to_string());
    let mut steps = 0;
    while let Some(at) = cursor {
        let result = ReadReadingUseCase::new(opened.repository.clone(), opened.units.clone())
            .execute(ReadReadingCommand {
                from: at,
                unit: RequestedTextUnitKind::Sentence,
                max_chars: Some(16_000),
                direction: None,
                back: 0,
            })
            .await
            .expect("read");
        for item in &result.items {
            text.push_str(&item.text);
            text.push('\n');
        }
        cursor = result.next;
        steps += 1;
        assert!(steps < 200, "the read walk does not end: {text:?}");
    }
    text
}

/// The committed pdfTeX fixture (`Type 1`, built-in encoding, no `/ToUnicode`) carries `$0.5\%$`
/// and `$10^{-12}$`; a `TJ` gap next to the period and the minus is not a word gap, so `read`
/// hands the reader the numbers the page draws.
#[tokio::test]
async fn the_pdftex_fixture_reads_zero_point_five_percent_and_minus_twelve() {
    let directory = tempdir().expect("temp directory");
    let fixture = std::path::Path::new("tests/fixtures/pdf_tex/type1-builtin.pdf");
    std::fs::copy(fixture, directory.path().join("type1-builtin.pdf"))
        .expect("the fixture PDF is committed");
    let opened = open(directory.path(), "type1-builtin.pdf").await;
    let text = read_all(&opened).await;

    assert!(text.contains("0.5%"), "0.5% missing from {text:?}");
    assert!(
        text.contains("10\u{2212}12"),
        "10\u{2212}12 missing from {text:?}"
    );
    assert!(!text.contains("0 . 5%"), "0 . 5% still there in {text:?}");
    assert!(
        !text.contains("10 \u{2212} 12"),
        "10 \u{2212} 12 still there in {text:?}"
    );
}

/// A one-page PDF whose font maps code 65 to the glyph name `ffi`: lopdf resolves the name to
/// U+FB03, the shape the corpus's CFF Computer Modern fonts have.
fn ligature_pdf() -> Vec<u8> {
    let mut document = PdfDocument::with_version("1.5");
    let pages_id = document.new_object_id();
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "ABCDEF+CMR10",
        "Encoding" => dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![
                Object::Integer(65),
                Object::Name(b"ffi".to_vec()),
            ],
        },
    });
    let resources_id = document.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 720.into()]),
            Operation::new(
                "Tj",
                vec![Object::String(
                    b"The e\x41cient firm hires two people.".to_vec(),
                    StringFormat::Literal,
                )],
            ),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        content.encode().expect("fixture content encodes"),
    ));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "Resources" => Object::Reference(resources_id),
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    document.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    document
        .save_to(&mut bytes)
        .expect("fixture PDF serializes");
    bytes
}

/// `search("efficient")` finds a line whose font decoded the ligature to U+FB03.
#[tokio::test]
async fn a_search_for_the_letters_finds_a_ligature_code_point() {
    let directory = tempdir().expect("temp directory");
    tokio::fs::write(directory.path().join("ligature.pdf"), ligature_pdf())
        .await
        .expect("the fixture PDF is written");
    let opened = open(directory.path(), "ligature.pdf").await;

    let text = read_all(&opened).await;
    assert!(
        text.contains("efficient"),
        "efficient missing from {text:?}"
    );
    assert!(!text.contains('\u{fb03}'), "U+FB03 still in {text:?}");

    let index = Arc::new(InMemorySearchIndex::default());
    index.index(&opened.document).await.expect("index the PDF");
    let searched = SearchDocumentUseCase::new(index, opened.repository.clone())
        .execute(SearchDocumentCommand {
            document_id: opened.document.id.clone(),
            query: "efficient".into(),
            limit: 10,
        })
        .await
        .expect("search");
    assert!(
        !searched.hits.is_empty(),
        "search(\"efficient\") found nothing in {text:?}"
    );
    assert!(
        searched.hits[0].snippet.contains("efficient"),
        "the hit does not quote the word: {:?}",
        searched.hits[0].snippet
    );
}
