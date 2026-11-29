use std::io::{Cursor, Write};

use reading_mcp::application::ports::{DocumentRepository, Parser, RetrievedResource};
use reading_mcp::domain::{
    DocumentSource, MediaType, NORMALIZED_BLOCK_MODEL_VERSION, NormalizedBlockKind,
    NormalizedTextRange,
};
use reading_mcp::infrastructure::SqliteDocumentRepository;
use reading_mcp::parsing::{ArchiveLimits, EpubParser, HtmlParser};
use tempfile::tempdir;
use zip::write::{SimpleFileOptions, ZipWriter};

#[tokio::test]
async fn html_native_blocks_are_exact_section_content_slices() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body>
<h1 id="chapter">Chapter</h1>
<p id="p1">First <b>paragraph</b>.</p>
<blockquote id="quote">Quoted text.</blockquote>
<ul><li id="item">Item text.</li></ul>
<pre id="code">let x = 1;
line2</pre>
<table id="table"><tr><td>A</td><td>B</td></tr></table>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");

    let map = document
        .normalized_block_map()
        .expect("block metadata should be valid")
        .expect("HTML should persist a block map");
    assert_eq!(map.schema_version, NORMALIZED_BLOCK_MODEL_VERSION);
    assert_eq!(map.blocks.len(), 5);
    assert_eq!(
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>(),
        vec![
            NormalizedBlockKind::Paragraph,
            NormalizedBlockKind::BlockQuote,
            NormalizedBlockKind::ListItem,
            NormalizedBlockKind::Preformatted,
            NormalizedBlockKind::Table,
        ]
    );

    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    assert_eq!(owner.title, "Chapter");
    assert_eq!(
        owner.content,
        "First paragraph.\n\nQuoted text.\n\nItem text.\n\nlet x = 1;\nline2\n\nA | B"
    );

    let expected = [
        "First paragraph.",
        "Quoted text.",
        "Item text.",
        "let x = 1;\nline2",
        "A | B",
    ];
    for (source_order, (block, expected_text)) in map.blocks.iter().zip(expected).enumerate() {
        assert_eq!(block.source_order, source_order);
        assert_eq!(block.block_index, source_order + 1);
        assert_eq!(
            owner
                .normalized_text_slice(block.normalized_range)
                .expect("block range must resolve"),
            expected_text
        );
    }
    assert_eq!(map.blocks[0].native_anchor.as_deref(), Some("p1"));
    assert_eq!(map.blocks[0].native_location.as_deref(), Some("html:#p1"));
}

#[tokio::test]
async fn epub_ordered_list_items_carry_their_ordinal() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body>
<h1>Lists</h1>
<ol start="3"><li>Alpha item.</li><li>Beta item.</li></ol>
<ol type="a"><li>Gamma item.</li></ol>
<ol type="A" start="26"><li>Delta item.</li><li>Epsilon item.</li></ol>
<ol type="i" start="4"><li>Zeta item.</li></ol>
<ol type="I" reversed><li>Eta item.</li><li>Theta item.</li></ol>
<ol><li value="7">Iota item.</li><li>Kappa item.</li></ol>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");

    assert_eq!(
        block_texts(&document),
        vec![
            "3. Alpha item.",
            "4. Beta item.",
            "a. Gamma item.",
            "Z. Delta item.",
            "AA. Epsilon item.",
            "iv. Zeta item.",
            "II. Eta item.",
            "I. Theta item.",
            "7. Iota item.",
            "8. Kappa item.",
        ]
    );
}

#[tokio::test]
async fn unordered_and_already_numbered_list_items_are_unchanged() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body>
<h1>Lists</h1>
<ul><li>Plain item.</li></ul>
<ol><li>1. First numbered item.</li><li>Second item.</li></ol>
<ol type="a"><li>a) Lettered item.</li></ol>
<p>3. Not a list item.</p>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");

    assert_eq!(
        block_texts(&document),
        vec![
            "Plain item.",
            "1. First numbered item.",
            "2. Second item.",
            "a) Lettered item.",
            "3. Not a list item.",
        ]
    );
}

#[tokio::test]
async fn epub_ordered_item_with_two_paragraphs_keeps_its_ordinal_once() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body>
<h1>Lists</h1>
<ol start="4"><li><p>First paragraph.</p><p>Second paragraph.</p></li><li>Plain item.</li></ol>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");

    // The marker belongs to the item, so it goes on the item's first paragraph only.
    assert_eq!(
        block_texts(&document),
        vec!["4. First paragraph.", "Second paragraph.", "5. Plain item."]
    );
}

fn block_texts(document: &reading_mcp::domain::Document) -> Vec<String> {
    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    map.blocks
        .iter()
        .map(|block| {
            document
                .find_section(&block.owner_section_id)
                .expect("block owner should exist")
                .normalized_text_slice(block.normalized_range)
                .expect("block range should resolve")
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn epub_pre_with_one_div_per_line_keeps_line_breaks() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_fixture_with_pre_chapter(
            r#"<h1 id="chapter">Listings</h1>
<pre id="listing"><code><div>width = 3;</div>
<div>height = width * 2;</div>
<div>area = width * height;</div></code></pre>"#,
        )))
        .await
        .expect("EPUB should parse");
    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");
    assert_eq!(map.blocks.len(), 1);
    assert_eq!(map.blocks[0].kind, NormalizedBlockKind::Preformatted);

    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    let expected = "width = 3;\nheight = width * 2;\narea = width * height;";
    assert_eq!(owner.content, expected);
    assert_eq!(
        owner
            .normalized_text_slice(map.blocks[0].normalized_range)
            .expect("range should resolve"),
        expected
    );

    // One unit per listing, as before: the lines are joined inside the unit, not split into
    // units of their own.
    let units = document.paragraph_text_units().units;
    assert_eq!(units.len(), 1);
    assert_eq!(units[0].text, expected);
}

#[tokio::test]
async fn pre_line_breaks_come_from_br_and_block_children_but_not_from_inline_markup() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body><h1>Chapter</h1>
<pre id="br">first();<br>second();</pre>
<pre id="literal">  keep = 1;
  keep += 2;</pre>
<pre id="inline">call(<code>a</code>+<b>b</b>)</pre>
<p id="paragraph">one <br> two</p>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");
    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    assert_eq!(
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>(),
        vec![
            NormalizedBlockKind::Preformatted,
            NormalizedBlockKind::Preformatted,
            NormalizedBlockKind::Preformatted,
            NormalizedBlockKind::Paragraph,
        ]
    );
    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    let texts = map
        .blocks
        .iter()
        .map(|block| {
            owner
                .normalized_text_slice(block.normalized_range)
                .expect("range should resolve")
        })
        .collect::<Vec<_>>();
    assert_eq!(texts[0], "first();\nsecond();");
    // A listing that already had literal newlines is byte-identical: its indentation is code.
    assert_eq!(texts[1], "keep = 1;\n  keep += 2;");
    // Inline markup still concatenates: no new line is invented around it.
    assert_eq!(texts[2], "call(a+b)");
    // Outside `<pre>` nothing changes: a `<br>` in a paragraph is still one line.
    assert_eq!(texts[3], "one two");
}

#[tokio::test]
async fn pre_line_break_keeps_the_indentation_of_the_next_line() {
    let document = HtmlParser
        .parse(html_resource(
            "<html><body><h1>Chapter</h1>\n<pre id=\"listing\"><code><div>if (ready) {</div>\u{a0}\u{a0}\u{a0}\u{a0}<div>start();</div><div>}</div></code></pre>\n</body></html>",
        ))
        .await
        .expect("HTML should parse");
    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    assert_eq!(map.blocks.len(), 1);
    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    // The run of `U+00A0` between the line elements indents the line it precedes; it does not
    // trail the line before it, and the pretty-printing around it adds no blank line.
    assert_eq!(
        owner
            .normalized_text_slice(map.blocks[0].normalized_range)
            .expect("range should resolve"),
        "if (ready) {\n\u{a0}\u{a0}\u{a0}\u{a0}start();\n}"
    );
}

#[tokio::test]
async fn headingless_html_blocks_keep_contiguous_source_order() {
    let document = HtmlParser
        .parse(html_resource(
            "<html><body><p>First.</p><p>Second.</p></body></html>",
        ))
        .await
        .expect("headingless HTML should parse");
    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    assert_eq!(map.blocks.len(), 2);
    assert_eq!(map.blocks[0].source_order, 0);
    assert_eq!(map.blocks[1].source_order, 1);
}

#[tokio::test]
async fn epub_blockquote_with_three_paragraphs_emits_three_blocks() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body>
<h1 id="chapter">Chapter</h1>
<blockquote id="quote"><p>First quoted sentence.</p><p>Second quoted sentence.</p><p>Third quoted sentence.</p></blockquote>
<ul><li id="steps"><p>Step one.</p><p>Step two.</p></li></ul>
<p>After the quote.</p>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");

    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    assert_eq!(
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>(),
        vec![
            NormalizedBlockKind::BlockQuote,
            NormalizedBlockKind::BlockQuote,
            NormalizedBlockKind::BlockQuote,
            NormalizedBlockKind::ListItem,
            NormalizedBlockKind::ListItem,
            NormalizedBlockKind::Paragraph,
        ]
    );

    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    assert_eq!(
        owner.content,
        "First quoted sentence.\n\nSecond quoted sentence.\n\nThird quoted sentence.\n\nStep one.\n\nStep two.\n\nAfter the quote."
    );

    let expected = [
        "First quoted sentence.",
        "Second quoted sentence.",
        "Third quoted sentence.",
        "Step one.",
        "Step two.",
        "After the quote.",
    ];
    for (source_order, (block, expected_text)) in map.blocks.iter().zip(expected).enumerate() {
        assert_eq!(block.source_order, source_order);
        assert_eq!(block.block_index, source_order + 1);
        assert_eq!(
            owner
                .normalized_text_slice(block.normalized_range)
                .expect("block range must resolve"),
            expected_text
        );
        assert_eq!(owner.content.matches(expected_text).count(), 1);
    }

    // The container's anchor still locates every paragraph it was split into.
    assert_eq!(map.blocks[0].native_anchor.as_deref(), Some("quote"));
    assert_eq!(map.blocks[2].native_anchor.as_deref(), Some("quote"));
    assert_eq!(map.blocks[3].native_anchor.as_deref(), Some("steps"));
    assert_eq!(map.blocks[5].native_anchor.as_deref(), None);
}

#[tokio::test]
async fn epub_container_without_paragraph_children_stays_one_block() {
    let document = HtmlParser
        .parse(html_resource(
            r#"<html><body>
<h1 id="chapter">Chapter</h1>
<blockquote id="plain">Quoted line one.<br/>Quoted line two.</blockquote>
<ul><li id="item">Item one. Item two.</li></ul>
<ul><li id="outer"><p>Outer step.</p><blockquote><p>Nested note.</p></blockquote></li></ul>
</body></html>"#,
        ))
        .await
        .expect("HTML should parse");

    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");

    // A quote or item with no `<p>` child keeps its whole text in one block, exactly as before.
    assert_eq!(
        owner
            .normalized_text_slice(map.blocks[0].normalized_range)
            .expect("block range must resolve"),
        "Quoted line one.Quoted line two."
    );
    assert_eq!(
        owner
            .normalized_text_slice(map.blocks[1].normalized_range)
            .expect("block range must resolve"),
        "Item one. Item two."
    );
    // An item whose text is not all inside its paragraphs (here a nested quote) is not split, so
    // the nested text is still there and is emitted once.
    assert_eq!(
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>(),
        vec![
            NormalizedBlockKind::BlockQuote,
            NormalizedBlockKind::ListItem,
            NormalizedBlockKind::ListItem,
        ]
    );
    assert_eq!(
        owner
            .normalized_text_slice(map.blocks[2].normalized_range)
            .expect("block range must resolve"),
        "Outer step.Nested note."
    );
    assert_eq!(owner.content.matches("Nested note.").count(), 1);
    assert_eq!(owner.content.matches("Outer step.").count(), 1);
}

#[tokio::test]
async fn normalized_block_map_round_trips_through_sqlite_document_repository() {
    let document = HtmlParser
        .parse(html_resource(
            "<html><body><h1>Chapter</h1><p id='p'>Body.</p><pre>code();</pre></body></html>",
        ))
        .await
        .expect("HTML should parse");
    let expected = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");

    let directory = tempdir().expect("temp directory");
    let path = directory.path().join("state.sqlite");
    let repository = SqliteDocumentRepository::open(&path).expect("repository should open");
    repository
        .save(document.clone())
        .await
        .expect("document should persist");
    drop(repository);

    let reopened = SqliteDocumentRepository::open(&path).expect("repository should reopen");
    let restored = reopened
        .get(&document.id)
        .await
        .expect("repository read should succeed")
        .expect("document should exist");
    assert_eq!(
        restored
            .normalized_block_map()
            .expect("restored block map should validate")
            .expect("restored block map should exist"),
        expected
    );
}

#[tokio::test]
async fn epub_blocks_are_remapped_to_reconciled_section_identity_and_native_location() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_fixture()))
        .await
        .expect("EPUB should parse");
    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");
    assert_eq!(map.blocks.len(), 2);

    let first = &map.blocks[0];
    assert!(first.owner_section_id.0.starts_with("section://epub-1/"));
    let owner = document
        .find_section(&first.owner_section_id)
        .expect("remapped block owner should exist");
    assert_eq!(owner.title, "Publisher Chapter");
    assert_eq!(
        owner
            .normalized_text_slice(first.normalized_range)
            .expect("range should resolve"),
        "Opening paragraph."
    );
    assert_eq!(first.native_anchor.as_deref(), Some("p1"));
    assert_eq!(
        first.native_location.as_deref(),
        Some("epub:OPS/chapter.xhtml#p1")
    );
    assert_eq!(map.blocks[1].kind, NormalizedBlockKind::Preformatted);
}

#[tokio::test]
async fn epub_note_marker_spaces_are_removed() {
    let document = HtmlParser
        .parse(html_resource(
            r##"<html><body>
<h1>Chapter</h1>
<p id="glued">（见附注）<a href="#n2"><sup>②</sup></a> 。其余文字照旧。</p>
<p id="brackets">前一句 <sup>【7】</sup>，后一句。</p>
<p id="plain">这一段引用（见 ① 节）保持原样。</p>
<p id="link">这一段引用 <a href="appendix.xhtml">see</a> 保持原样。</p>
</body></html>"##,
        ))
        .await
        .expect("HTML should parse");
    let map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("HTML should persist a block map");
    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    let block_text = |index: usize| {
        owner
            .normalized_text_slice(map.blocks[index].normalized_range)
            .expect("block range must resolve")
            .to_string()
    };

    assert_eq!(map.blocks.len(), 4);
    // The marker inside its own element annotates the word before it: both spaces go.
    assert_eq!(block_text(0), "（见附注）②。其余文字照旧。");
    assert_eq!(block_text(1), "前一句【7】，后一句。");
    // A bracket the author typed as text keeps the spacing of a real aside.
    assert_eq!(block_text(2), "这一段引用（见 ① 节）保持原样。");
    // A link to another page is content, not a note reference, even when it is short.
    assert_eq!(block_text(3), "这一段引用 see 保持原样。");

    let units = document.paragraph_text_units().units;
    assert_eq!(
        units
            .iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>(),
        vec![
            "（见附注）②。其余文字照旧。",
            "前一句【7】，后一句。",
            "这一段引用（见 ① 节）保持原样。",
            "这一段引用 see 保持原样。",
        ]
    );
}

#[tokio::test]
async fn block_map_presence_is_part_of_normalized_hash_and_text_unit_identity() {
    let document = HtmlParser
        .parse(html_resource(
            "<html><body><h1>Chapter</h1><p>One sentence.</p></body></html>",
        ))
        .await
        .expect("HTML should parse");
    let hash = document.normalized_document_hash();
    let paragraph_ids = document
        .paragraph_text_units()
        .units
        .into_iter()
        .map(|unit| unit.id)
        .collect::<Vec<_>>();

    let mut without_blocks = document.clone();
    without_blocks.metadata.remove("normalized_block_map");
    without_blocks
        .metadata
        .remove("normalized_block_map_version");
    without_blocks.metadata.remove("normalized_blocks");

    assert_ne!(without_blocks.normalized_document_hash(), hash);
    assert_ne!(
        without_blocks
            .paragraph_text_units()
            .units
            .into_iter()
            .map(|unit| unit.id)
            .collect::<Vec<_>>(),
        paragraph_ids
    );
}

#[tokio::test]
async fn block_native_location_is_not_part_of_normalized_hash_v2() {
    let document = HtmlParser
        .parse(html_resource(
            "<html><body><h1>Chapter</h1><p id='body'>One sentence.</p></body></html>",
        ))
        .await
        .expect("HTML should parse");
    let expected = document.normalized_document_hash();
    let mut changed = document.clone();
    let mut map = changed
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    map.blocks[0].native_location = Some("html:#different-provenance-only-location".into());
    changed
        .set_normalized_block_map(map)
        .expect("changed block map should remain valid");

    assert_eq!(changed.normalized_document_hash(), expected);
}

#[tokio::test]
async fn normalized_block_validator_rejects_overlap_and_bad_source_order() {
    let document = HtmlParser
        .parse(html_resource(
            "<html><body><h1>Chapter</h1><p>First.</p><p>Second.</p></body></html>",
        ))
        .await
        .expect("HTML should parse");
    let mut map = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");

    map.blocks[1].source_order = 9;
    assert!(document.validate_normalized_block_map(&map).is_err());

    let mut overlap = document
        .normalized_block_map()
        .expect("block map should validate")
        .expect("block map should exist");
    let first = overlap.blocks[0].normalized_range;
    overlap.blocks[1].normalized_range =
        NormalizedTextRange::new(first.end() - 1, overlap.blocks[1].normalized_range.end())
            .expect("range should be ordered");
    assert!(document.validate_normalized_block_map(&overlap).is_err());
}

#[tokio::test]
async fn epub_table_emits_one_block_per_row_with_column_separators() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_body_fixture(
            r#"<table id="grid">
<thead><tr><th>Alpha</th><th>Beta</th></tr></thead>
<tbody><tr><td>1</td><td>2</td></tr><tr><td></td><td>3</td></tr></tbody>
</table>"#,
        )))
        .await
        .expect("EPUB should parse");

    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");
    assert_eq!(map.blocks.len(), 3, "one block per table row");
    assert!(
        map.blocks
            .iter()
            .all(|block| block.kind == NormalizedBlockKind::Table),
        "every row keeps the table kind: {:?}",
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>()
    );

    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("row owner should exist");
    let rows = map
        .blocks
        .iter()
        .map(|block| {
            owner
                .normalized_text_slice(block.normalized_range)
                .expect("row range should resolve")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        vec!["Alpha | Beta", "1 | 2", "| 3"],
        "cells are separated and an empty cell keeps its column"
    );
    assert_eq!(
        owner.content, "Alpha | Beta\n\n1 | 2\n\n| 3",
        "the header row is its own block"
    );

    // One row, one unit: the table is still coarse, and every row is now its own unit.
    let units = document
        .try_paragraph_text_units()
        .expect("row units should materialize")
        .units;
    assert_eq!(
        units
            .iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>(),
        vec!["Alpha | Beta", "1 | 2", "| 3"]
    );

    // The element's own anchor belongs to the first row only: no native location repeats.
    assert_eq!(map.blocks[0].native_anchor.as_deref(), Some("grid"));
    assert!(
        map.blocks[1..]
            .iter()
            .all(|block| block.native_anchor.is_none()),
        "later rows must not claim the table anchor again"
    );
}

#[tokio::test]
async fn epub_table_rows_leave_every_other_block_unchanged() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_body_fixture(
            r#"<p id="prose">Alpha | Beta is prose, not a table row.</p>
<ul><li id="item">one | two</li></ul>
<pre id="code">let x = 1 | 2;</pre>
<table id="single"><tr><td>only</td></tr></table>
<table id="gap"><tr><td></td><td></td></tr></table>"#,
        )))
        .await
        .expect("EPUB should parse");

    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");
    assert_eq!(
        map.blocks.len(),
        4,
        "a row with no text at all still emits no block"
    );
    assert_eq!(
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>(),
        vec![
            NormalizedBlockKind::Paragraph,
            NormalizedBlockKind::ListItem,
            NormalizedBlockKind::Preformatted,
            NormalizedBlockKind::Table,
        ]
    );

    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("block owner should exist");
    let texts = map
        .blocks
        .iter()
        .map(|block| {
            owner
                .normalized_text_slice(block.normalized_range)
                .expect("block range should resolve")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        texts,
        vec![
            "Alpha | Beta is prose, not a table row.",
            "one | two",
            "let x = 1 | 2;",
            "only",
        ],
        "a pipe outside a table is text; a one-row table is one block"
    );
}

#[tokio::test]
async fn epub_table_caption_and_rows_are_each_their_own_block() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_body_fixture(
            r#"<table id="grid">
<caption>Table 1 Sample data</caption>
<thead><tr><th>Alpha</th><th>Beta</th></tr></thead>
<tbody><tr><td>1</td><td>2</td></tr></tbody>
</table>"#,
        )))
        .await
        .expect("EPUB should parse");

    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");
    assert_eq!(
        map.blocks.len(),
        3,
        "the caption and each row is its own block"
    );
    assert!(
        map.blocks
            .iter()
            .all(|block| block.kind == NormalizedBlockKind::Table),
        "caption and rows keep the table kind: {:?}",
        map.blocks
            .iter()
            .map(|block| block.kind)
            .collect::<Vec<_>>()
    );

    let owner = document
        .find_section(&map.blocks[0].owner_section_id)
        .expect("row owner should exist");
    let blocks = map
        .blocks
        .iter()
        .map(|block| {
            owner
                .normalized_text_slice(block.normalized_range)
                .expect("block range should resolve")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        blocks,
        vec!["Table 1 Sample data", "Alpha | Beta", "1 | 2"],
        "the caption is a block, and each row is one block"
    );
}

#[tokio::test]
async fn epub_center_caption_is_an_ordinary_block() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_caption_fixture()))
        .await
        .expect("EPUB should parse");
    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");

    let texts = map
        .blocks
        .iter()
        .map(|block| {
            let owner = document
                .find_section(&block.owner_section_id)
                .expect("block owner should exist");
            (
                block.kind,
                owner
                    .normalized_text_slice(block.normalized_range)
                    .expect("range should resolve")
                    .to_string(),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        texts,
        vec![
            (NormalizedBlockKind::Paragraph, "Lead-in text.".into()),
            (NormalizedBlockKind::Paragraph, "图 9 示例流程".into()),
            (NormalizedBlockKind::Paragraph, "图 10 另一示例".into()),
        ]
    );
}

#[tokio::test]
async fn epub_caption_container_with_a_block_child_is_not_a_block() {
    let document = EpubParser::new(ArchiveLimits::default())
        .parse(epub_resource(build_epub_nested_caption_fixture()))
        .await
        .expect("EPUB should parse");
    let map = document
        .normalized_block_map()
        .expect("EPUB block map should validate")
        .expect("EPUB block map should exist");

    let texts = map
        .blocks
        .iter()
        .map(|block| {
            let owner = document
                .find_section(&block.owner_section_id)
                .expect("block owner should exist");
            (
                block.kind,
                owner
                    .normalized_text_slice(block.normalized_range)
                    .expect("range should resolve")
                    .to_string(),
            )
        })
        .collect::<Vec<_>>();

    // The centered paragraph keeps its own block: the container is not merged into one run-on
    // range. The image's alt text and an image-only container emit nothing.
    assert_eq!(
        texts,
        vec![(NormalizedBlockKind::Paragraph, "Centered paragraph.".into())]
    );
}

fn html_resource(source: &str) -> RetrievedResource {
    RetrievedResource {
        source: DocumentSource("memory:block.html".into()),
        final_source: DocumentSource("memory:block.html".into()),
        media_type: MediaType("text/html".into()),
        bytes: source.as_bytes().to_vec(),
        etag: None,
        last_modified: None,
        metadata: Default::default(),
    }
}

fn epub_resource(bytes: Vec<u8>) -> RetrievedResource {
    RetrievedResource {
        source: DocumentSource("memory:block.epub".into()),
        final_source: DocumentSource("memory:block.epub".into()),
        media_type: MediaType("application/epub+zip".into()),
        bytes,
        etag: None,
        last_modified: None,
        metadata: Default::default(),
    }
}

fn build_epub_body_fixture(body: &str) -> Vec<u8> {
    build_epub_fixture_with_chapter(
        "Row Book",
        "Row Chapter",
        &format!(
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
<h1 id="chapter">Row Chapter</h1>
{body}
</body></html>"#
        ),
    )
}

fn build_epub_caption_fixture() -> Vec<u8> {
    build_epub_fixture_with_chapter(
        "Caption Book",
        "Caption Chapter",
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
<h1 id="chapter">Caption Chapter</h1>
<p>Lead-in text.</p>
<p><img src="figure1.png" alt="figure1"/></p>
<center>图 9 示例流程</center>
<figure><img src="figure2.png" alt="figure2"/><figcaption>图 10 另一示例</figcaption></figure>
</body></html>"#,
    )
}

fn build_epub_nested_caption_fixture() -> Vec<u8> {
    build_epub_fixture_with_chapter(
        "Nested Caption Book",
        "Nested Caption Chapter",
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
<h1 id="chapter">Nested Caption Chapter</h1>
<center><p>Centered paragraph.</p></center>
<center><img src="figure3.png" alt="alt text must never become a unit"/></center>
</body></html>"#,
    )
}

fn build_epub_fixture_with_chapter(title: &str, chapter: &str, chapter_body: &str) -> Vec<u8> {
    build_zip(&[
        ("mimetype", "application/epub+zip"),
        (
            "META-INF/container.xml",
            r#"<?xml version="1.0"?>
<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>
<rootfile full-path="OPS/package.opf" media-type="application/oebps-package+xml"/>
</rootfiles></container>"#,
        ),
        (
            "OPS/package.opf",
            &format!(
                r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title></metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="chapter" href="chapter.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="chapter"/></spine>
</package>"#
            ),
        ),
        (
            "OPS/nav.xhtml",
            &format!(
                r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body>
<nav epub:type="toc"><ol><li><a href="chapter.xhtml#chapter">{chapter}</a></li></ol></nav>
</body></html>"#
            ),
        ),
        ("OPS/chapter.xhtml", chapter_body),
    ])
}

fn build_epub_fixture() -> Vec<u8> {
    build_epub_fixture_with_pre_chapter(
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
<h1 id="chapter">Visible Chapter</h1>
<p id="p1">Opening paragraph.</p>
<pre>let x = 1;</pre>
</body></html>"#,
    )
}

fn build_epub_fixture_with_pre_chapter(chapter: &str) -> Vec<u8> {
    build_zip(&[
        ("mimetype", "application/epub+zip"),
        (
            "META-INF/container.xml",
            r#"<?xml version="1.0"?>
<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>
<rootfile full-path="OPS/package.opf" media-type="application/oebps-package+xml"/>
</rootfiles></container>"#,
        ),
        (
            "OPS/package.opf",
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Block Book</dc:title></metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="chapter" href="chapter.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="chapter"/></spine>
</package>"#,
        ),
        (
            "OPS/nav.xhtml",
            r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body>
<nav epub:type="toc"><ol><li><a href="chapter.xhtml#chapter">Publisher Chapter</a></li></ol></nav>
</body></html>"#,
        ),
        ("OPS/chapter.xhtml", chapter),
    ])
}

fn build_zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    for (name, content) in entries {
        writer.start_file(*name, options).expect("ZIP entry");
        writer.write_all(content.as_bytes()).expect("ZIP content");
    }
    writer.finish().expect("ZIP finish").into_inner()
}
