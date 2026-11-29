//! Traditional ↔ Simplified folding in search: a query in either script finds the other, the hit
//! still quotes the book's own script, and the two search indexes agree.

use reading_mcp::application::ports::{
    DocumentRepository, LexicalSearchHit, Parser, RetrievedResource, SearchHitKind, SearchIndex,
};
use reading_mcp::domain::{Document, DocumentSource, MediaType};
use reading_mcp::infrastructure::{
    InMemorySearchIndex, SqliteDocumentRepository, SqliteSearchIndex,
};
use reading_mcp::parsing::TextParser;

/// The Traditional half of the fixture, and the Simplified half. Every pair is invented text of the
/// same shape as the phrases the study used.
const TRADITIONAL: &str = "培養觀察能力需要練習。這批數據來自三組樣本。系統會把資訊整理成報表。\
                           青銅鼎放在展廳東側。";
const SIMPLIFIED: &str = "培养观察能力需要练习。这批数据来自三组样本。系统会把信息整理成报表。\
                          青铜鼎放在展厅东侧。";

fn resource(text: String) -> RetrievedResource {
    RetrievedResource {
        source: DocumentSource("memory:han-fold.txt".into()),
        final_source: DocumentSource("memory:han-fold.txt".into()),
        media_type: MediaType("text/plain".into()),
        bytes: text.into_bytes(),
        etag: None,
        last_modified: None,
        metadata: Default::default(),
    }
}

async fn fixture() -> Document {
    let text = format!("{TRADITIONAL}\n\n{SIMPLIFIED}\n");
    TextParser
        .parse(resource(text))
        .await
        .expect("parse the fold fixture")
}

/// The in-memory index, the scan over a freshly stored document, and the scan over the caller's own
/// units must return the same hits for every query.
async fn both_indexes(document: &Document) -> (InMemorySearchIndex, SqliteSearchIndex) {
    let memory = InMemorySearchIndex::default();
    memory.index(document).await.expect("index in memory");

    let directory = tempfile::tempdir().expect("temp directory");
    let database = directory.path().join("han-fold.sqlite");
    let repository = SqliteDocumentRepository::open(&database).expect("repository");
    repository
        .save(document.clone())
        .await
        .expect("save the document");
    let scanned = SqliteSearchIndex::open(&database).expect("scan index");
    scanned.index(document).await.expect("index stored text");
    (memory, scanned)
}

async fn hits(index: &dyn SearchIndex, document: &Document, query: &str) -> Vec<LexicalSearchHit> {
    index
        .search_lexical(&document.id, query, 50)
        .await
        .unwrap_or_else(|error| panic!("search {query:?}: {error}"))
        .hits
}

fn snippets(hits: &[LexicalSearchHit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.snippet.as_str()).collect()
}

#[tokio::test]
async fn a_traditional_query_finds_the_simplified_unit_and_the_reverse() {
    let document = fixture().await;
    let (memory, scanned) = both_indexes(&document).await;

    for (query, expected) in [
        // `培養` is found by `培养`, and `培养` by `培養`.
        ("培养", ["培養觀察能力需要練習。", "培养观察能力需要练习。"]),
        ("培養", ["培養觀察能力需要練習。", "培养观察能力需要练习。"]),
        // `數據` / `数据`.
        ("数据", ["這批數據來自三組樣本。", "这批数据来自三组样本。"]),
        ("數據", ["這批數據來自三組樣本。", "这批数据来自三组样本。"]),
        // A phrase-table pair, which no character table can reach.
        (
            "信息",
            ["系統會把資訊整理成報表。", "系统会把信息整理成报表。"],
        ),
        (
            "資訊",
            ["系統會把資訊整理成報表。", "系统会把信息整理成报表。"],
        ),
        // A character pair whose forms must stay apart: only the `鼎` units come back.
        ("鼎", ["青銅鼎放在展廳東側。", "青铜鼎放在展厅东侧。"]),
    ] {
        let memory_hits = hits(&memory, &document, query).await;
        let scanned_hits = hits(&scanned, &document, query).await;
        assert_eq!(
            scanned_hits, memory_hits,
            "the scan and the in-memory index must agree on {query:?}"
        );
        let found = snippets(&scanned_hits);
        for snippet in expected {
            assert!(
                found.contains(&snippet),
                "query {query:?} must return {snippet:?}; got {found:?}"
            );
        }
    }
}

/// The reader's text is never rewritten: a hit quotes the script its own unit is written in, even
/// when the query came in the other script.
#[tokio::test]
async fn a_hit_quotes_the_script_of_its_own_unit() {
    let document = fixture().await;
    let (_, scanned) = both_indexes(&document).await;

    let traditional = hits(&scanned, &document, "培养").await;
    assert!(
        snippets(&traditional).contains(&"培養觀察能力需要練習。"),
        "a Traditional unit must keep its own script: {:?}",
        snippets(&traditional)
    );
    let simplified = hits(&scanned, &document, "培養").await;
    assert!(
        snippets(&simplified).contains(&"培养观察能力需要练习。"),
        "a Simplified unit must keep its own script: {:?}",
        snippets(&simplified)
    );
}

/// Folding must not merge two different characters, and it must not lose a hit the plain scan finds.
#[tokio::test]
async fn folding_keeps_unrelated_characters_apart() {
    let document = fixture().await;
    let (_, scanned) = both_indexes(&document).await;

    let drum = hits(&scanned, &document, "鼓").await;
    assert!(
        drum.is_empty(),
        "the fixture has no `鼓`, so a `鼓` search must be empty: {:?}",
        snippets(&drum)
    );
    let cauldron = hits(&scanned, &document, "鼎").await;
    let sentences = cauldron
        .iter()
        .filter(|hit| hit.candidate_kind == SearchHitKind::Sentence)
        .map(|hit| hit.snippet.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        sentences,
        ["青銅鼎放在展廳東側。", "青铜鼎放在展厅东侧。"],
        "one sentence per script"
    );
}
