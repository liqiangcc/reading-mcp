//! A phrase matches across spaces, width and quote style: the phrase test compares the query and
//! the unit on a compacted form — fullwidth folded to ASCII, whitespace and punctuation stripped,
//! quote and dash styles with them — and width folding happens before tokenizing, so a fullwidth
//! Latin query is the ASCII word. When the strict query matches nothing, the relaxed answer says
//! so instead of silently dropping tokens.
//!
//! Every fixture phrase is invented text of the same shape as the study's variants.

use super::v2_mcp;

use serde_json::{Value, json};
use v2_mcp::{call, flat_text, payload, start_client, v2_open};

/// One markdown chapter with the phrases the variants are run against: a curly-quoted term, an
/// ASCII term with one space, fullwidth punctuation and an em dash, plus filler sentences that hold
/// the loose tokens separately so a partial match has something to land on.
fn phrase_book() -> &'static str {
    "# Variants\n\n\
     He pointed at the \u{201C}zephyr slate\u{201D} on the wall.\n\n\
     AlphaQuest 索引 keeps the table in memory.\n\n\
     The dash joins them \u{2014}\u{2014}内核 without a pause.\n\n\
     The year 1970年 started the count.\n\n\
     A zephyr drifts over the distant meadow.\n\n\
     The quarry holds still water.\n\n\
     AlphaQuest appears alone here, and 索引 sits apart in this sentence.\n"
}

async fn search(client: &v2_mcp::Client, doc: &str, query: &str) -> Value {
    payload(
        &call(
            client,
            "search",
            json!({ "doc": doc, "query": query, "limit": 10 }),
        )
        .await,
    )
}

/// Every variant of one phrase must find the unit that holds the phrase, on page 1, with the
/// phrase in the first hit's snippet.
#[tokio::test]
async fn a_phrase_matches_across_spaces_width_and_quote_style() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let path = directory.path().join("variants.md");
    tokio::fs::write(&path, phrase_book())
        .await
        .expect("fixture should be written");
    let client = start_client(directory.path(), &directory.path().join("state")).await;
    let doc = v2_open(&client, &path).await["doc"]
        .as_str()
        .expect("doc handle")
        .to_owned();

    // (variant query, the text the first hit's snippet must carry)
    for (query, expected) in [
        // A straight quote against the book's curly one.
        ("\"zephyr slate\"", "zephyr slate"),
        // An extra, doubled, tabbed or newline space inside the phrase.
        ("AlphaQuest  索引", "AlphaQuest 索引"),
        ("AlphaQuest\t索引", "AlphaQuest 索引"),
        ("AlphaQuest\n索引", "AlphaQuest 索引"),
        // Fullwidth Latin against the halfwidth word.
        ("ＡｌｐｈａＱｕｅｓｔ 索引", "AlphaQuest 索引"),
        // Two hyphens and a spaced hyphen against the em dash.
        ("--内核", "——内核"),
        ("- 内核", "——内核"),
        // Fullwidth digits against the halfwidth year.
        ("１９７０年", "1970年"),
    ] {
        let found = search(&client, &doc, query).await;
        let hits = found["hits"].as_array().expect("hits");
        assert!(!hits.is_empty(), "{query:?} must find its unit: {found}");
        let snippet = hits[0][1].as_str().expect("snippet");
        assert!(
            snippet.contains(expected),
            "the first hit of {query:?} is the phrase's unit: {found}"
        );
        let handle = hits[0][0].as_str().expect("handle");
        let read = payload(&call(&client, "read", json!({ "from": handle })).await);
        assert!(
            flat_text(&read).contains(expected),
            "the hit of {query:?} reads at the phrase: {read}"
        );
    }

    client.cancel().await.expect("client should close cleanly");
}

/// A query that should not match still does not match, and a multi-token query whose strict form
/// finds nothing is answered as relaxed instead of silently dropping tokens.
#[tokio::test]
async fn a_non_phrase_does_not_match_and_a_relaxed_answer_says_so() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let path = directory.path().join("variants.md");
    tokio::fs::write(&path, phrase_book())
        .await
        .expect("fixture should be written");
    let client = start_client(directory.path(), &directory.path().join("state")).await;
    let doc = v2_open(&client, &path).await["doc"]
        .as_str()
        .expect("doc handle")
        .to_owned();

    // `zephyr quarry` never occurs in one unit: each token appears in its own sentence, so the
    // strict all-token query matches nothing and the answer must say the fallback ran.
    let found = search(&client, &doc, "zephyr quarry").await;
    assert_eq!(
        found["relaxed"], true,
        "the strict query matched nothing, so the answer is relaxed: {found}"
    );
    for hit in found["hits"].as_array().expect("hits") {
        assert!(
            !hit[1].as_str().expect("snippet").contains("zephyr quarry"),
            "no hit may carry a phrase the book does not hold: {found}"
        );
    }

    // A strict answer carries no relaxed flag at all.
    let found = search(&client, &doc, "AlphaQuest 索引").await;
    assert!(
        found.get("relaxed").is_none() || found["relaxed"] == false,
        "a strict answer is not relaxed: {found}"
    );

    // A query whose tokens are absent entirely stays empty.
    let found = search(&client, &doc, "unicorn teleport").await;
    assert!(
        found["hits"].as_array().expect("hits").is_empty(),
        "absent tokens find nothing: {found}"
    );

    client.cancel().await.expect("client should close cleanly");
}

/// A book where one bare word stands in several units and one unit holds it behind a dash, and one
/// where a word ends a sentence: the punctuated query must rank the punctuated unit first, while a
/// bare query keeps finding every unit. All text is invented.
fn punctuation_book() -> &'static str {
    "# Dash\n\n\
     The bare word 内核 appears here without a dash.\n\n\
     The bare word 内核 appears again in this later sentence.\n\n\
     The dash joins them \u{2014}\u{2014}内核 without a pause.\n\n\
     One more bare 内核 sentence closes the note.\n\n\
     ## Stop\n\n\
     This unit talks about 索引 in the middle of the sentence.\n\n\
     This unit ends with the word 索引\u{3002}\n\n\
     A third unit mentions 索引 again and runs on without one.\n"
}

/// The first hit of `query`, its snippet, and the count the answer reports.
async fn first_hit(client: &v2_mcp::Client, doc: &str, query: &str) -> (String, usize) {
    let found = search(client, doc, query).await;
    let hits = found["hits"].as_array().expect("hits");
    assert!(!hits.is_empty(), "{query:?} must find its units: {found}");
    (
        hits[0][1].as_str().expect("snippet").to_owned(),
        found["total"].as_u64().expect("total") as usize,
    )
}

#[tokio::test]
async fn a_punctuated_query_ranks_the_literal_phrase_first() {
    let directory = tempfile::tempdir().expect("temporary directory should be created");
    let path = directory.path().join("punctuation.md");
    tokio::fs::write(&path, punctuation_book())
        .await
        .expect("fixture should be written");
    let client = start_client(directory.path(), &directory.path().join("state")).await;
    let doc = v2_open(&client, &path).await["doc"]
        .as_str()
        .expect("doc handle")
        .to_owned();

    // Every dash style of the same punctuated phrase ranks the unit holding it first, and the same
    // count: the punctuation styles fold, so all three queries answer with one phrase.
    let mut dash_totals = Vec::new();
    for query in ["\u{2014}\u{2014}内核", "--内核", "- 内核"] {
        let (snippet, total) = first_hit(&client, &doc, query).await;
        assert!(
            snippet.contains("——内核"),
            "the first hit of {query:?} is the punctuated unit: {snippet:?}"
        );
        dash_totals.push(total);
    }
    assert_eq!(
        dash_totals,
        vec![4, 4, 4],
        "every dash style reaches the same four units"
    );

    // The bare word still finds the same four units, but the dash bonus belongs to the punctuated
    // unit alone, so the bare query does not rank it first.
    let (bare_snippet, bare_total) = first_hit(&client, &doc, "内核").await;
    assert_eq!(bare_total, 4, "the bare query reaches the same units");
    assert!(
        !bare_snippet.contains("——内核"),
        "without the dash the phrase bonus is the bare word's, so the first hit is the first unit: {bare_snippet:?}"
    );

    // A full stop at the end of the phrase behaves the same way, in either stop style.
    for query in ["索引\u{3002}", "索引."] {
        let (snippet, total) = first_hit(&client, &doc, query).await;
        assert!(
            snippet.contains("索引。"),
            "the first hit of {query:?} is the unit ending with the stop: {snippet:?}"
        );
        assert_eq!(total, 3, "the punctuated query reaches the three units");
    }
    let (open_snippet, open_total) = first_hit(&client, &doc, "索引").await;
    assert_eq!(open_total, 3, "the bare query reaches the same units");
    assert!(
        !open_snippet.contains("索引。"),
        "without the stop the first hit is the first unit: {open_snippet:?}"
    );

    client.cancel().await.expect("client should close cleanly");
}
