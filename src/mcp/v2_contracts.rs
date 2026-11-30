//! The v2 tool wire contracts: `open`, `read`, `browse`, `outline`, `search`, `cite` and
//! `source_view`.
//!
//! Every v2 tool answers with one compact JSON text in `content` and never with
//! `structuredContent` or an `outputSchema`, so the whole payload is exactly the bytes the model
//! reads. `cite` is the only tool that returns long fields on purpose.

use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::contracts::TextLocatorDto;
use crate::application::cite_reading::{CITE_VERSIONS, CiteReadingItem, CiteReadingResult};
use crate::application::open_reading::OpenReadingResult;
use crate::application::outline_reading::{
    DEFAULT_OUTLINE_DEPTH, DEFAULT_OUTLINE_LIMIT, OutlineReadingResult,
};
use crate::application::ports::{SourceViewLimitDetail, SourceViewLimitKind};
use crate::application::read_reading::{ReadReadingItem, ReadReadingResult};
use crate::application::reading_error::{ReadingError, ReadingErrorCode};
use crate::application::search_reading::{DEFAULT_SEARCH_LIMIT, SearchReadingResult};
use crate::domain::TextLocator;

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct OpenRequest {
    /// Path or HTTPS URL.
    pub source: String,
    /// Re-read changed bytes.
    #[serde(default)]
    pub refresh: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ReadRequest {
    /// Handle or next value.
    pub from: String,
    /// sentence or paragraph.
    #[serde(default)]
    pub unit: Option<String>,
    /// Batch char budget.
    #[serde(default)]
    pub max_chars: Option<usize>,
    /// forward or backward.
    #[serde(default)]
    pub direction: Option<String>,
    /// Items before.
    #[serde(default)]
    pub back: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct BrowseRequest {
    /// Directory; omit for roots.
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct OutlineRequest {
    /// Document or section.
    pub at: String,
    /// Levels below at.
    #[serde(default = "default_outline_depth")]
    pub depth: usize,
    /// Nodes per answer.
    #[serde(default = "default_outline_limit")]
    pub limit: usize,
    /// Prior next.
    #[serde(default)]
    pub cursor: Option<String>,
}

fn default_outline_depth() -> usize {
    DEFAULT_OUTLINE_DEPTH
}

fn default_outline_limit() -> usize {
    DEFAULT_OUTLINE_LIMIT
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct SearchRequest {
    /// Document handle.
    pub doc: String,
    /// Search text.
    pub query: String,
    /// Hits to return.
    #[serde(default = "default_search_reading_limit")]
    pub limit: usize,
}

fn default_search_reading_limit() -> usize {
    DEFAULT_SEARCH_LIMIT
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct CiteRequest {
    /// One or more handles.
    pub at: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct SourceViewRequest {
    /// Any handle.
    pub at: String,
}

/// The compact `open` answer.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct OpenView {
    pub doc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub format: &'static str,
    pub sections: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub chars: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top: Vec<(String, String)>,
    #[serde(skip_serializing_if = "is_zero")]
    pub more_top: usize,
}

impl From<OpenReadingResult> for OpenView {
    fn from(result: OpenReadingResult) -> Self {
        Self {
            doc: result.handle,
            title: result.title,
            format: result.format,
            sections: result.sections,
            chars: result.chars,
            top: result.top,
            more_top: result.more_top,
        }
    }
}

/// The compact `read` answer for one item: the item's text, its next handle, and what a caller
/// cannot see in the item alone.
#[derive(Debug, Serialize, PartialEq)]
pub struct FlatReadView {
    /// The returned item's handle, only when it is not byte-identical to `from`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// The section, only when the item is position 0 of its section stream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<SectionRef>,
    /// The lowercase snake-case `kind` of a whole paragraph returned in sentence mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Why a whole paragraph came back in sentence mode: the v1 code `cite` reports for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degradation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// A section named without a position, for the single-item answer.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SectionRef {
    pub s: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
}

impl FlatReadView {
    pub fn new(result: ReadReadingResult, from: &str) -> Self {
        let section = result
            .sections
            .into_iter()
            .next()
            .map(|section| SectionRef {
                s: section.handle,
                title: section.title,
            });
        let item = result.items.into_iter().next();
        let (at, kind, degradation, text) = match item {
            Some(item) => (
                (item.handle != from).then_some(item.handle),
                item.kind,
                item.degradation,
                Some(item.text),
            ),
            None => (None, None, None, None),
        };
        Self {
            at,
            section,
            kind,
            degradation,
            text,
            next: result.next,
        }
    }
}

/// The compact `read` answer for a batch.
#[derive(Debug, Serialize, PartialEq)]
pub struct ReadView {
    pub items: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<SectionView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<usize>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SectionView {
    pub at: usize,
    pub s: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
}

impl From<ReadReadingResult> for ReadView {
    fn from(result: ReadReadingResult) -> Self {
        Self {
            items: result.items.into_iter().map(item_value).collect(),
            sections: result
                .sections
                .into_iter()
                .map(|section| SectionView {
                    at: section.at,
                    s: section.handle,
                    title: section.title,
                })
                .collect(),
            next: result.next,
            anchor: result.anchor,
        }
    }
}

fn item_value(item: ReadReadingItem) -> Value {
    let mut parts = vec![Value::String(item.handle), Value::String(item.text)];
    if let Some(kind) = item.kind {
        parts.push(Value::String(kind));
    }
    Value::Array(parts)
}

/// The compact `outline` answer: `[[handle, title, level, chars], ...]` and the next cursor.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct OutlineView {
    pub items: Vec<(String, String, u8, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

impl From<OutlineReadingResult> for OutlineView {
    fn from(result: OutlineReadingResult) -> Self {
        Self {
            items: result
                .items
                .into_iter()
                .map(|item| (item.handle, item.title, item.level, item.chars))
                .collect(),
            next: result.next,
        }
    }
}

/// The compact `search` answer: the match count, the sections the hits live in, and the hits.
///
/// `total` is the number of units in the document the query matches — a sentence, a paragraph no
/// sentence of which matched, or a section title — not the size of this page: a word occurring
/// twice reads 2, a word occurring a thousand times reads 1000, however small `limit` is. It counts
/// exactly the hits a caller can page through: a paragraph copy a matching sentence already
/// answers is neither a hit nor a count.
///
/// A hit is `[handle, snippet, kind]`. `handle` names the unit the match was found in and `kind`
/// says which it is: `sentence`, `paragraph` (a list item, blockquote, code block or a paragraph
/// that is streamed whole) or `section` (a match in the section title). `read`, `cite` and
/// `outline` accept all three handles. The hits are spread across sections: the best hit of every
/// matching section comes first, then the second hits, so a page of ten covers up to ten sections
/// instead of one section's whole match list. There is no cursor; a larger `limit` pages further,
/// and every hit of a section eventually surfaces because the ordering does not depend on `limit`.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SearchView {
    pub total: usize,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub sections: Map<String, Value>,
    pub hits: Vec<Value>,
    /// Whether the strict all-token query matched nothing and the hits are the relaxed any-token
    /// ranking. Absent for a strict answer; present and `true` when some query tokens never
    /// matched, so a caller is never shown silently partial results.
    #[serde(skip_serializing_if = "is_false")]
    pub relaxed: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl From<SearchReadingResult> for SearchView {
    fn from(result: SearchReadingResult) -> Self {
        let mut sections = Map::new();
        for (handle, title) in result.sections {
            sections.insert(handle, Value::String(title));
        }
        Self {
            total: result.total,
            sections,
            relaxed: result.relaxed,
            hits: result
                .hits
                .into_iter()
                .map(|hit| {
                    Value::Array(vec![
                        Value::String(hit.handle),
                        Value::String(hit.snippet),
                        Value::String(hit.kind.as_str().to_owned()),
                    ])
                })
                .collect(),
        }
    }
}

/// The compact `cite` answer: one citation per requested handle.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct CiteView {
    pub items: Vec<Value>,
}

impl From<CiteReadingResult> for CiteView {
    fn from(result: CiteReadingResult) -> Self {
        Self {
            items: result.items.into_iter().map(cite_value).collect(),
        }
    }
}

fn cite_value(item: CiteReadingItem) -> Value {
    let (normalization_version, normalized_document_hash_version, segmentation_version) =
        CITE_VERSIONS;
    let mut citation = Map::new();
    citation.insert("at".into(), Value::String(item.at));
    if let Some(locator) = item.locator {
        citation.insert("locator".into(), locator_value(&locator));
    }
    if let Some(effective_kind) = item.effective_kind {
        citation.insert(
            "effective_kind".into(),
            Value::String(effective_kind.into()),
        );
    }
    if let Some(degradation) = item.degradation {
        citation.insert("degradation".into(), Value::String(degradation.into()));
    }
    if let Some(source_position) = item.source_position {
        citation.insert("src".into(), Value::String(source_position));
    }
    if let Some(page) = item.page {
        citation.insert("page".into(), json!(page));
    }
    let mut identity = Map::new();
    identity.insert("id".into(), Value::String(item.document_id));
    identity.insert("content_hash".into(), Value::String(item.content_hash));
    identity.insert(
        "normalized_document_hash".into(),
        Value::String(item.normalized_document_hash),
    );
    identity.insert("norm".into(), Value::String(normalization_version.into()));
    identity.insert(
        "ndh".into(),
        Value::String(normalized_document_hash_version.into()),
    );
    identity.insert("seg".into(), Value::String(segmentation_version.into()));
    citation.insert("doc".into(), Value::Object(identity));
    Value::Object(citation)
}

fn locator_value(locator: &TextLocator) -> Value {
    let dto = TextLocatorDto {
        document_id: locator.document_id.0.clone(),
        content_hash: locator.content_hash.0.clone(),
        normalized_document_hash: locator.normalized_document_hash.0.clone(),
        owner_section_id: locator.owner_section_id.0.clone(),
        section_path: locator.section_path.clone(),
        paragraph_index: locator.paragraph_index,
        sentence_index: locator.sentence_index,
        normalized_range: locator.normalized_range.map(|range| {
            super::contracts::NormalizedRangeDto {
                start: range.start(),
                end: range.end(),
            }
        }),
        segmentation_version: locator.segmentation_version.clone(),
        native_location: locator.native_location.clone(),
    };
    serde_json::to_value(dto).unwrap_or(Value::Null)
}

/// The v2 error body: one code, one short Chinese hint, and a retry only when it is exactly right.
#[derive(Debug, Serialize, PartialEq)]
pub struct ErrorView {
    pub error: &'static str,
    pub hint: String,
    /// The first readable section after the empty one, for `empty_section`: `[handle, title]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<Value>,
}

impl ErrorView {
    /// `retry` is the tool arguments to repeat the call with, when the tool layer can build them.
    pub fn new(error: &ReadingError, retry: Option<Value>) -> Self {
        Self {
            error: error.code.as_str(),
            hint: hint(error),
            next: error
                .empty_section_next()
                .map(|(handle, title)| (handle.clone(), title.clone())),
            retry,
        }
    }
}

fn hint(error: &ReadingError) -> String {
    match error.code {
        ReadingErrorCode::NotOpened => {
            "该文档尚未在本服务中打开，请先用 open 打开文件。".to_owned()
        }
        ReadingErrorCode::UnknownHandle => {
            "句柄指向的内容不存在，请用 open 重新打开文件后使用新返回的句柄。".to_owned()
        }
        ReadingErrorCode::StaleHandle => {
            "句柄已过期（文档内容或分段版本已变化），请用 open 重新打开文件。".to_owned()
        }
        ReadingErrorCode::TooLong => too_long_hint(error),
        ReadingErrorCode::InvalidArgument => invalid_argument_hint(error),
        ReadingErrorCode::TooLarge => too_large_hint(error),
        ReadingErrorCode::BlockedSource => {
            "该来源被安全策略拒绝：只允许已授权的本地目录和公开 HTTPS 地址。".to_owned()
        }
        ReadingErrorCode::FetchFailed => format!(
            "获取来源失败，请等待 {} 秒后用相同参数重试。",
            FETCH_RETRY_WAIT_SECONDS
        ),
        ReadingErrorCode::OcrRequired => ocr_required_hint(error),
        ReadingErrorCode::Unreadable => {
            "来源无法解析或文本编码不受支持，请确认文件格式与编码后重新 open。".to_owned()
        }
        ReadingErrorCode::Internal => {
            "服务内部错误（存储或索引失败），请稍后重试；若持续失败请检查服务状态。".to_owned()
        }
        ReadingErrorCode::EmptySection => empty_section_hint(error),
    }
}

/// An `empty_section` hint says the asked-for section has no text and points at the first readable
/// section the walk would have continued from — the exact section the answer also names: after it
/// reading forward, before it reading backward.
fn empty_section_hint(error: &ReadingError) -> String {
    let backward = error.detail.starts_with("backward:");
    match (error.empty_section_next(), backward) {
        (Some((_, title)), false) => {
            format!("请求的节没有文本内容，请从下一可读节《{title}》继续阅读。")
        }
        (Some((_, title)), true) => {
            format!("请求的节没有文本内容，请从向前相邻的可读节《{title}》继续阅读。")
        }
        (None, false) => "请求的节没有文本内容，且其后没有可读的节。".to_owned(),
        (None, true) => "请求的节没有文本内容，且其前没有可读的节。".to_owned(),
    }
}

/// How long a `fetch_failed` hint asks the caller to wait.
pub const FETCH_RETRY_WAIT_SECONDS: u64 = 30;

/// The two routes that work when a source has no usable text layer: a copy that has one, or a
/// server that runs OCR. Enabling OCR locally is not among them, because a reader cannot.
const OCR_REQUIRED_ROUTES: &str =
    "请改用带文字层的版本（例如离线 OCR 后的 PDF 或文本），或在支持 OCR 的服务上重新 open。";

/// A `too_large` answer is source-view specific when the renderer reported which limit a page
/// hit: the document is fine, only the original-page image cannot be rendered, and the text is
/// still readable. Every other limit rejection keeps the generic advice.
fn too_large_hint(error: &ReadingError) -> String {
    match error.source_view() {
        Some(detail) => source_view_limit_hint(detail),
        None => "来源超出资源上限（文件或 OCR 输入过大），请换一个更小的来源。".to_owned(),
    }
}

/// The source-view `too_large` hint names the page, the limit and the two numbers when the
/// renderer measured them, e.g. "第 3 页的原页图像超出渲染上限（解码后的 PDF 流 27,000,000 字节
/// > 上限 16,777,216 字节），无法显示；正文仍可用 read / cite 阅读。"
fn source_view_limit_hint(detail: &SourceViewLimitDetail) -> String {
    let (name, unit) = match detail.kind {
        SourceViewLimitKind::DecodedStreamBytes => ("解码后的 PDF 流", "字节"),
        SourceViewLimitKind::EmbeddedImagePixels => ("嵌入图像的像素数", "像素"),
        SourceViewLimitKind::PageDimensions => ("页面尺寸", "像素"),
        SourceViewLimitKind::RenderedPixels => ("渲染像素数", "像素"),
        SourceViewLimitKind::ImageBytes => ("图像字节数", "字节"),
        SourceViewLimitKind::PageCount => ("页数", "页"),
        SourceViewLimitKind::DocumentObjects => ("文档对象数", "个"),
        SourceViewLimitKind::Timeout => ("渲染时间", "毫秒"),
    };
    let page = detail.page;
    let reason = match (detail.measured, detail.limit) {
        (Some(measured), Some(limit)) => format!(
            "{name} {} {unit} > 上限 {} {unit}",
            grouped(measured),
            grouped(limit)
        ),
        _ => format!("{name}超出上限"),
    };
    format!(
        "第 {page} 页的原页图像超出渲染上限（{reason}），无法显示；正文仍可用 read / cite 阅读。"
    )
}

/// `27_000_000` renders as `27,000,000`, matching the grouped numbers in the other v2 hints.
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// `ocr_required` says what was found when the parser measured it, and offers the same two routes
/// either way.
fn ocr_required_hint(error: &ReadingError) -> String {
    match (error.pages, error.characters) {
        (Some(pages), Some(characters)) => format!(
            "该 PDF 没有可用的文字层（{pages} 页只取到 {characters} 个字符），需要 OCR：{OCR_REQUIRED_ROUTES}"
        ),
        _ => format!("该来源没有可用的文字层，需要 OCR：{OCR_REQUIRED_ROUTES}"),
    }
}

fn too_long_hint(error: &ReadingError) -> String {
    let Some(chars) = error.chars else {
        return format!(
            "请求超出资源上限，请减小 max_chars 或改用 unit=sentence：{}",
            error.detail
        );
    };
    if chars <= crate::application::read_reading::MAX_BATCH_CHARS {
        format!("首项有 {chars} 个字符，超过 max_chars；已按该字符数给出重试参数。")
    } else {
        format!("首项有 {chars} 个字符，超过 16000 上限；请改用 unit=sentence 逐句读取。")
    }
}

fn invalid_argument_hint(error: &ReadingError) -> String {
    match error.field {
        Some("from") => format!(
            "from 必须是文档/节/段落/句子句柄（d<key>~<chk>[.s<key>[.p<n>[.<n>]]]）或后向游标（b:<section>.<S|P>.<pos>）。{}",
            error.detail
        ),
        Some("unit") => "unit 只能是 sentence 或 paragraph。".to_owned(),
        Some("direction") => {
            "direction 只能是 forward 或 backward，且必须与游标前缀一致（b: 为 backward）。"
                .to_owned()
        }
        Some("max_chars") => "max_chars 必须是 1 到 16000 之间的整数。".to_owned(),
        Some("back") => "back 必须是 0 到 50 之间的整数。".to_owned(),
        _ => format!("请求参数无效：{}", error.detail),
    }
}

/// The `retry` object for a `too_long` answer: the same call with the item's own char count.
pub fn too_long_retry(request: &ReadRequest, error: &ReadingError) -> Option<Value> {
    let chars = error.chars?;
    if chars > crate::application::read_reading::MAX_BATCH_CHARS {
        return None;
    }
    let mut retry = Map::new();
    retry.insert("from".into(), Value::String(request.from.clone()));
    retry.insert("max_chars".into(), json!(chars));
    if let Some(unit) = &request.unit {
        retry.insert("unit".into(), Value::String(unit.clone()));
    }
    if let Some(direction) = &request.direction {
        retry.insert("direction".into(), Value::String(direction.clone()));
    } else if request.from.starts_with("b:") {
        retry.insert("direction".into(), Value::String("backward".into()));
    }
    if let Some(back) = request.back.filter(|back| *back > 0) {
        retry.insert("back".into(), json!(back));
    }
    Some(Value::Object(retry))
}

fn stale_target(error: &ReadingError) -> Option<&str> {
    (error.code == ReadingErrorCode::StaleHandle).then_some(error.retry_handle()?)
}

/// The `retry` object of a proven stale `read`: the same call with `from` replaced by the current handle.
pub fn stale_read_retry(request: &ReadRequest, error: &ReadingError) -> Option<Value> {
    let target = stale_target(error)?;
    let mut retry = Map::new();
    retry.insert("from".into(), Value::String(target.to_owned()));
    if let Some(unit) = &request.unit {
        retry.insert("unit".into(), Value::String(unit.clone()));
    }
    if let Some(max_chars) = request.max_chars {
        retry.insert("max_chars".into(), json!(max_chars));
    }
    if let Some(direction) = &request.direction {
        retry.insert("direction".into(), Value::String(direction.clone()));
    } else if request.from.starts_with("b:") {
        // A `b:` cursor carries its direction. Its proven retry is the current item handle, which
        // does not, so the argument object must say backward explicitly to repeat the same read.
        retry.insert("direction".into(), Value::String("backward".into()));
    }
    if let Some(back) = request.back.filter(|back| *back > 0) {
        retry.insert("back".into(), json!(back));
    }
    Some(Value::Object(retry))
}

pub fn stale_outline_retry(request: &OutlineRequest, error: &ReadingError) -> Option<Value> {
    if request.cursor.is_some() {
        return None;
    }
    let target = stale_target(error)?;
    let mut retry = Map::new();
    retry.insert("at".into(), Value::String(target.to_owned()));
    retry.insert("depth".into(), json!(request.depth));
    retry.insert("limit".into(), json!(request.limit));
    Some(Value::Object(retry))
}

pub fn stale_search_retry(request: &SearchRequest, error: &ReadingError) -> Option<Value> {
    let target = stale_target(error)?;
    Some(json!({
        "doc": target,
        "query": request.query,
        "limit": request.limit,
    }))
}

pub fn stale_cite_retry(request: &CiteRequest, error: &ReadingError) -> Option<Value> {
    let target = stale_target(error)?;
    let source = error.retry_source()?;
    let at = request
        .at
        .iter()
        .map(|handle| {
            if handle == source {
                target.to_owned()
            } else {
                handle.clone()
            }
        })
        .collect::<Vec<_>>();
    Some(json!({ "at": at }))
}

pub fn stale_source_view_retry(
    _request: &SourceViewRequest,
    error: &ReadingError,
) -> Option<Value> {
    let target = stale_target(error)?;
    Some(json!({ "at": target }))
}

/// The `retry` object of an `empty_section` answer: the same read from the first readable section
/// after the empty one, exactly the section the `next` field names. When the document has no
/// readable section after it there is nothing to retry, and the answer carries no `retry`.
pub fn empty_section_read_retry(request: &ReadRequest, error: &ReadingError) -> Option<Value> {
    if error.code != ReadingErrorCode::EmptySection {
        return None;
    }
    let (handle, _) = error.empty_section_next()?;
    let mut retry = Map::new();
    retry.insert("from".into(), Value::String(handle.clone()));
    if let Some(unit) = &request.unit {
        retry.insert("unit".into(), Value::String(unit.clone()));
    }
    if let Some(max_chars) = request.max_chars {
        retry.insert("max_chars".into(), json!(max_chars));
    }
    if let Some(direction) = &request.direction {
        retry.insert("direction".into(), Value::String(direction.clone()));
    }
    if let Some(back) = request.back.filter(|back| *back > 0) {
        retry.insert("back".into(), json!(back));
    }
    Some(Value::Object(retry))
}

/// The `retry` object of a v2 error, or `None` when repeating the call would not be exactly right.
pub fn retry_for(error: &ReadingError) -> Option<Value> {
    match error.code {
        ReadingErrorCode::FetchFailed => Some(json!({ "wait_seconds": FETCH_RETRY_WAIT_SECONDS })),
        // `too_long` carries its own retry, built from the request by `too_long_retry`, and
        // `empty_section` carries its own, built by `empty_section_read_retry`.
        ReadingErrorCode::NotOpened
        | ReadingErrorCode::UnknownHandle
        | ReadingErrorCode::StaleHandle
        | ReadingErrorCode::TooLong
        | ReadingErrorCode::InvalidArgument
        | ReadingErrorCode::TooLarge
        | ReadingErrorCode::BlockedSource
        | ReadingErrorCode::OcrRequired
        | ReadingErrorCode::Unreadable
        | ReadingErrorCode::Internal
        | ReadingErrorCode::EmptySection => None,
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// One tool answer: the compact JSON text, and nothing else.
pub fn text_result<T: Serialize>(value: &T) -> CallToolResult {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// One v2 error answer: `isError`, with the compact JSON body as the only text.
pub fn error_result(error: &ReadingError, retry: Option<Value>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        serde_json::to_string(&ErrorView::new(error, retry)).unwrap_or_else(|_| "{}".to_owned()),
    )])
}

#[cfg(test)]
mod tests {
    use super::{
        CiteView, ErrorView, FlatReadView, OpenView, OutlineView, ReadView, SearchView,
        SectionView, item_value, retry_for, too_long_retry,
    };
    use crate::application::cite_reading::{CiteReadingItem, CiteReadingResult};
    use crate::application::open_reading::OpenReadingResult;
    use crate::application::outline_reading::{OutlineReadingItem, OutlineReadingResult};
    use crate::application::ports::{
        ApplicationError, OcrRequiredDetail, SourceViewLimitDetail, SourceViewLimitKind,
    };
    use crate::application::read_reading::{
        ReadReadingItem, ReadReadingResult, ReadReadingSection,
    };
    use crate::application::reading_error::ReadingError;
    use crate::application::search_document::SearchCandidateKind;
    use crate::application::search_reading::{SearchReadingHit, SearchReadingResult};

    fn compact<T: serde::Serialize>(value: &T) -> String {
        serde_json::to_string(value).expect("the view serializes")
    }

    #[test]
    fn open_view_omits_empty_and_default_fields() {
        let view = OpenView::from(OpenReadingResult {
            handle: "d3~9f2c".into(),
            title: None,
            format: "epub",
            sections: 543,
            chars: 0,
            top: Vec::new(),
            more_top: 0,
        });
        assert_eq!(
            compact(&view),
            r#"{"doc":"d3~9f2c","format":"epub","sections":543}"#
        );
    }

    #[test]
    fn open_view_matches_the_contract_example_shape() {
        let view = OpenView::from(OpenReadingResult {
            handle: "d3~9f2c".into(),
            title: Some("宋史".into()),
            format: "epub",
            sections: 543,
            chars: 5_210_000,
            top: vec![("d3~9f2c.s0".into(), "本纪第一".into())],
            more_top: 45,
        });
        assert_eq!(
            compact(&view),
            r#"{"doc":"d3~9f2c","title":"宋史","format":"epub","sections":543,"chars":5210000,"top":[["d3~9f2c.s0","本纪第一"]],"more_top":45}"#
        );
    }

    #[test]
    fn read_view_carries_handles_text_and_optional_class() {
        let view = ReadView::from(ReadReadingResult {
            items: vec![
                ReadReadingItem {
                    handle: "d3~9f2c.s12.p4.2".into(),
                    text: "…text…".into(),
                    kind: None,
                    degradation: None,
                },
                ReadReadingItem {
                    handle: "d3~9f2c.s12.p5".into(),
                    text: "…table text…".into(),
                    kind: Some("table".into()),
                    degradation: Some("requested_sentence_but_non_prose_is_paragraph_only".into()),
                },
            ],
            sections: vec![ReadReadingSection {
                at: 1,
                handle: "d3~9f2c.s13".into(),
                title: "本纪第十三".into(),
            }],
            next: Some("d3~9f2c.s13.p1.1".into()),
            anchor: None,
        });
        assert_eq!(
            compact(&view),
            r#"{"items":[["d3~9f2c.s12.p4.2","…text…"],["d3~9f2c.s12.p5","…table text…","table"]],"sections":[{"at":1,"s":"d3~9f2c.s13","title":"本纪第十三"}],"next":"d3~9f2c.s13.p1.1"}"#
        );
    }

    #[test]
    fn read_view_omits_absent_fields() {
        let view = ReadView {
            items: vec![item_value(ReadReadingItem {
                handle: "d3~9f2c.s0.p1.1".into(),
                text: "a".into(),
                kind: None,
                degradation: None,
            })],
            sections: Vec::<SectionView>::new(),
            next: None,
            anchor: None,
        };
        assert_eq!(compact(&view), r#"{"items":[["d3~9f2c.s0.p1.1","a"]]}"#);
    }

    #[test]
    fn error_view_is_one_compact_object_and_retries_only_when_exact() {
        let error = ReadingError::too_long(900);
        assert_eq!(
            compact(&ErrorView::new(&error, None)),
            r#"{"error":"too_long","hint":"首项有 900 个字符，超过 max_chars；已按该字符数给出重试参数。"}"#
        );
        let huge = ReadingError::too_long(20_000);
        assert!(
            compact(&ErrorView::new(&huge, None)).contains("unit=sentence"),
            "an item above the batch limit must suggest sentence mode"
        );
        assert_eq!(
            compact(&ErrorView::new(&ReadingError::not_opened(), None)),
            r#"{"error":"not_opened","hint":"该文档尚未在本服务中打开，请先用 open 打开文件。"}"#
        );
    }

    #[test]
    fn ocr_required_hint_carries_the_measured_counts_and_both_routes() {
        let measured = ReadingError::from(ApplicationError::OcrRequired(
            OcrRequiredDetail::measured(4, 156),
        ));
        assert_eq!((measured.pages, measured.characters), (Some(4), Some(156)));
        let hint = compact(&ErrorView::new(&measured, None));
        assert_eq!(
            hint,
            r#"{"error":"ocr_required","hint":"该 PDF 没有可用的文字层（4 页只取到 156 个字符），需要 OCR：请改用带文字层的版本（例如离线 OCR 后的 PDF 或文本），或在支持 OCR 的服务上重新 open。"}"#
        );
        let hint = super::hint(&measured);
        assert!(hint.contains('4') && hint.contains("156"), "{hint}");
        assert!(hint.contains("离线 OCR 后的 PDF 或文本"), "{hint}");
        assert!(hint.contains("在支持 OCR 的服务上重新 open"), "{hint}");
        assert!(!hint.contains('/'), "a hint never carries a path: {hint}");
    }

    #[test]
    fn ocr_required_hint_without_evidence_keeps_both_routes_and_no_number() {
        for error in [
            ApplicationError::OcrRequired(OcrRequiredDetail::unmeasured()),
            ApplicationError::OcrNoSupportedProjection,
            ApplicationError::OcrFailed,
            ApplicationError::OcrUnavailable,
        ] {
            let mapped = ReadingError::from(error);
            assert_eq!(mapped.code.as_str(), "ocr_required");
            assert_eq!((mapped.pages, mapped.characters), (None, None));
            let hint = super::hint(&mapped);
            assert!(!hint.chars().any(|c| c.is_ascii_digit()), "{hint}");
            assert!(hint.contains("离线 OCR 后的 PDF 或文本"), "{hint}");
            assert!(hint.contains("在支持 OCR 的服务上重新 open"), "{hint}");
            assert!(!hint.contains('/'), "a hint never carries a path: {hint}");
        }
    }

    #[test]
    fn too_long_retry_repeats_the_call_with_the_item_char_count() {
        let request = super::ReadRequest {
            from: "d3~9f2c.s1.p2".into(),
            unit: Some("sentence".into()),
            max_chars: Some(100),
            direction: None,
            back: Some(0),
        };
        let retry = too_long_retry(&request, &ReadingError::too_long(900)).expect("a retry");
        assert_eq!(
            retry,
            serde_json::json!({"from":"d3~9f2c.s1.p2","max_chars":900,"unit":"sentence"})
        );
        assert!(too_long_retry(&request, &ReadingError::too_long(20_000)).is_none());
    }

    fn item(handle: &str, text: &str, kind: Option<&str>) -> ReadReadingItem {
        ReadReadingItem {
            handle: handle.into(),
            text: text.into(),
            kind: kind.map(str::to_owned),
            degradation: None,
        }
    }

    #[test]
    fn flat_view_is_one_object_in_contract_key_order() {
        let view = FlatReadView::new(
            ReadReadingResult {
                items: vec![item("d3~9f2c.s12.p4.3", "…text…", None)],
                sections: vec![ReadReadingSection {
                    at: 0,
                    handle: "d3~9f2c.s12".into(),
                    title: "本纪第十二".into(),
                }],
                next: Some("d3~9f2c.s12.p4.4".into()),
                anchor: None,
            },
            "d3~9f2c.s12",
        );
        assert_eq!(
            compact(&view),
            r#"{"at":"d3~9f2c.s12.p4.3","section":{"s":"d3~9f2c.s12","title":"本纪第十二"},"text":"…text…","next":"d3~9f2c.s12.p4.4"}"#
        );
    }

    #[test]
    fn flat_view_omits_at_when_from_is_the_items_own_handle() {
        let view = FlatReadView::new(
            ReadReadingResult {
                items: vec![item("d3~9f2c.s12.p4.3", "a", None)],
                sections: Vec::new(),
                next: None,
                anchor: None,
            },
            "d3~9f2c.s12.p4.3",
        );
        assert_eq!(compact(&view), r#"{"text":"a"}"#);
    }

    #[test]
    fn flat_view_carries_the_kind_of_a_non_prose_item() {
        let view = FlatReadView::new(
            ReadReadingResult {
                items: vec![item("d3~9f2c.s12.p5", "cell", Some("table"))],
                sections: Vec::new(),
                next: None,
                anchor: None,
            },
            "d3~9f2c.s12.p5",
        );
        assert_eq!(compact(&view), r#"{"kind":"table","text":"cell"}"#);
    }

    #[test]
    fn flat_view_carries_the_degradation_next_to_the_kind() {
        let view = FlatReadView::new(
            ReadReadingResult {
                items: vec![ReadReadingItem {
                    handle: "d3~9f2c.s12.p5".into(),
                    text: "a coarse paragraph".into(),
                    kind: Some("paragraph".into()),
                    degradation: Some("requested_sentence_but_paragraph_is_coarse_only".into()),
                }],
                sections: Vec::new(),
                next: None,
                anchor: None,
            },
            "d3~9f2c.s12.p5",
        );
        assert_eq!(
            compact(&view),
            r#"{"kind":"paragraph","degradation":"requested_sentence_but_paragraph_is_coarse_only","text":"a coarse paragraph"}"#
        );
    }

    #[test]
    fn only_fetch_failed_carries_a_retry_of_its_own() {
        // The approved table, one row per `ApplicationError` variant: its code and whether the
        // answer carries `retry`.
        let cases: Vec<(ApplicationError, &str, bool)> = vec![
            (ApplicationError::DocumentNotFound, "not_opened", false),
            (ApplicationError::SectionNotFound, "unknown_handle", false),
            (
                ApplicationError::StaleDocument("old".into()),
                "stale_handle",
                false,
            ),
            (
                ApplicationError::StaleLocator("old".into()),
                "stale_handle",
                false,
            ),
            (
                ApplicationError::StaleStructure("old".into()),
                "stale_handle",
                false,
            ),
            (
                ApplicationError::InvalidRequest("bad".into()),
                "invalid_argument",
                false,
            ),
            (
                ApplicationError::InvalidLocator("bad".into()),
                "invalid_argument",
                false,
            ),
            (
                ApplicationError::InvalidCursor("bad".into()),
                "invalid_argument",
                false,
            ),
            (
                ApplicationError::StaleCursor("old".into()),
                "invalid_argument",
                false,
            ),
            (
                ApplicationError::CursorTargetMismatch("other".into()),
                "invalid_argument",
                false,
            ),
            (
                ApplicationError::CursorEncodingFailed("bad".into()),
                "invalid_argument",
                false,
            ),
            (
                ApplicationError::ResourceLimitExceeded("big".into()),
                "too_large",
                false,
            ),
            (ApplicationError::OcrResourceLimit, "too_large", false),
            (
                ApplicationError::BlockedSource("private".into()),
                "blocked_source",
                false,
            ),
            (
                ApplicationError::AuthenticationFailed("profile".into()),
                "blocked_source",
                false,
            ),
            (
                ApplicationError::OcrRequired(OcrRequiredDetail::unmeasured()),
                "ocr_required",
                false,
            ),
            (
                ApplicationError::OcrNoSupportedProjection,
                "ocr_required",
                false,
            ),
            (ApplicationError::OcrFailed, "ocr_required", false),
            (ApplicationError::OcrUnavailable, "ocr_required", false),
            (
                ApplicationError::RetrievalFailed("offline".into()),
                "fetch_failed",
                true,
            ),
            (ApplicationError::OcrBusy, "fetch_failed", true),
            (ApplicationError::OcrTimeout, "fetch_failed", true),
            (
                ApplicationError::ParseFailed("broken".into()),
                "unreadable",
                false,
            ),
            (
                ApplicationError::UnsupportedTextEncoding("utf-16".into()),
                "unreadable",
                false,
            ),
            (
                ApplicationError::RepositoryFailed("disk".into()),
                "internal",
                false,
            ),
            (
                ApplicationError::CacheFailed("disk".into()),
                "internal",
                false,
            ),
            (
                ApplicationError::IndexFailed("index".into()),
                "internal",
                false,
            ),
            (
                ApplicationError::TextUnitIndexFailed("sqlite".into()),
                "internal",
                false,
            ),
            (
                ApplicationError::SourceViewFailed("view".into()),
                "internal",
                false,
            ),
            (
                ApplicationError::SourceViewLimitExceeded(SourceViewLimitDetail::new(
                    3,
                    SourceViewLimitKind::DecodedStreamBytes,
                    Some(27_000_000),
                    Some(16_777_216),
                )),
                "too_large",
                false,
            ),
        ];
        for (error, code, has_retry) in cases {
            let mapped = ReadingError::from(error);
            assert_eq!(mapped.code.as_str(), code, "wrong code: {}", mapped.detail);
            assert_eq!(
                retry_for(&mapped).is_some(),
                has_retry,
                "wrong retry presence for {code}: {}",
                mapped.detail
            );
            if has_retry {
                assert_eq!(
                    retry_for(&mapped),
                    Some(serde_json::json!({ "wait_seconds": 30 }))
                );
            }
        }
        // `too_long` is built by `read` itself, and its retry needs the request.
        assert!(retry_for(&ReadingError::too_long(900)).is_none());
    }

    /// An `empty_section` answer names the first readable section in `next`, and its hint
    /// points at the same section; without a readable section after it neither field appears.
    #[test]
    fn empty_section_names_the_next_readable_section() {
        let error = ReadingError::empty_section(
            "section 0 carries no text",
            Some(("d3~9f2c.s1".into(), "Second Chapter".into())),
        );
        assert_eq!(error.code.as_str(), "empty_section");
        assert_eq!(
            compact(&ErrorView::new(&error, None)),
            r#"{"error":"empty_section","hint":"请求的节没有文本内容，请从下一可读节《Second Chapter》继续阅读。","next":["d3~9f2c.s1","Second Chapter"]}"#
        );
        let terminal = ReadingError::empty_section("section 0 carries no text", None);
        assert_eq!(
            compact(&ErrorView::new(&terminal, None)),
            r#"{"error":"empty_section","hint":"请求的节没有文本内容，且其后没有可读的节。"}"#
        );
        let backward = ReadingError::empty_section(
            "backward: section 0 carries no text",
            Some(("d3~9f2c.s0".into(), "First Chapter".into())),
        );
        assert!(
            compact(&ErrorView::new(&backward, None)).contains("向前相邻的可读节《First Chapter》"),
            "a backward walk names the readable section before the empty one"
        );
    }

    /// The `empty_section` retry repeats the caller's arguments with `from` replaced by the
    /// first readable section, and is absent when there is no such section.
    #[test]
    fn empty_section_retry_repeats_the_call_from_the_next_readable_section() {
        let request = super::ReadRequest {
            from: "d3~9f2c.s0".into(),
            unit: Some("sentence".into()),
            max_chars: Some(4000),
            direction: None,
            back: Some(2),
        };
        let error = ReadingError::empty_section(
            "section 0 carries no text",
            Some(("d3~9f2c.s1".into(), "Second Chapter".into())),
        );
        let retry = super::empty_section_read_retry(&request, &error).expect("a retry");
        assert_eq!(
            retry,
            serde_json::json!({"from":"d3~9f2c.s1","unit":"sentence","max_chars":4000,"back":2})
        );
        let terminal = ReadingError::empty_section("section 0 carries no text", None);
        assert!(super::empty_section_read_retry(&request, &terminal).is_none());
        // Only an `empty_section` answer carries this retry.
        assert!(super::empty_section_read_retry(&request, &ReadingError::too_long(900)).is_none());
    }

    /// Every source-view limit kind answers `too_large` with a hint naming the page, and the
    /// measured value and configured limit when the renderer knows them.
    #[test]
    fn source_view_limit_hint_names_the_page_the_limit_and_the_numbers() {
        let cases = [
            (
                SourceViewLimitKind::DecodedStreamBytes,
                "解码后的 PDF 流 27,000,000 字节 > 上限 16,777,216 字节",
                27_000_000,
                16_777_216,
            ),
            (
                SourceViewLimitKind::EmbeddedImagePixels,
                "嵌入图像的像素数 9,000,000 像素 > 上限 4,000,000 像素",
                9_000_000,
                4_000_000,
            ),
            (
                SourceViewLimitKind::PageDimensions,
                "页面尺寸 3,400 像素 > 上限 2,400 像素",
                3_400,
                2_400,
            ),
            (
                SourceViewLimitKind::RenderedPixels,
                "渲染像素数 9,000,000 像素 > 上限 4,000,000 像素",
                9_000_000,
                4_000_000,
            ),
            (
                SourceViewLimitKind::ImageBytes,
                "图像字节数 9,000,000 字节 > 上限 8,388,608 字节",
                9_000_000,
                8_388_608,
            ),
            (
                SourceViewLimitKind::PageCount,
                "页数 3,000 页 > 上限 2,000 页",
                3_000,
                2_000,
            ),
            (
                SourceViewLimitKind::DocumentObjects,
                "文档对象数 600,000 个 > 上限 500,000 个",
                600_000,
                500_000,
            ),
            (
                SourceViewLimitKind::Timeout,
                "渲染时间 10,000 毫秒 > 上限 10,000 毫秒",
                10_000,
                10_000,
            ),
        ];
        for (kind, expected_reason, measured, limit) in cases {
            let error = ReadingError::from(ApplicationError::SourceViewLimitExceeded(
                SourceViewLimitDetail::new(3, kind, Some(measured), Some(limit)),
            ));
            assert_eq!(error.code, super::ReadingErrorCode::TooLarge, "{kind:?}");
            let hint = super::hint(&error);
            assert_eq!(
                hint,
                format!(
                    "第 3 页的原页图像超出渲染上限（{expected_reason}），无法显示；正文仍可用 read / cite 阅读。"
                ),
                "{kind:?}"
            );
        }
    }

    /// Without measured numbers the hint still names the page and the limit kind.
    #[test]
    fn source_view_limit_hint_stays_named_when_unmeasured() {
        let error = ReadingError::from(ApplicationError::SourceViewLimitExceeded(
            SourceViewLimitDetail::new(7, SourceViewLimitKind::RenderedPixels, None, None),
        ));
        assert_eq!(
            super::hint(&error),
            "第 7 页的原页图像超出渲染上限（渲染像素数超出上限），无法显示；正文仍可用 read / cite 阅读。"
        );
    }

    /// A `too_large` that is not a source-view limit keeps the generic advice.
    #[test]
    fn other_too_large_keeps_the_generic_hint() {
        let error = ReadingError::from(ApplicationError::ResourceLimitExceeded("big".into()));
        assert!(error.source_view().is_none());
        assert_eq!(
            super::hint(&error),
            "来源超出资源上限（文件或 OCR 输入过大），请换一个更小的来源。"
        );
    }

    #[test]
    fn outline_view_is_compact_tuples_and_omits_an_absent_next() {
        let view = OutlineView::from(OutlineReadingResult {
            items: vec![OutlineReadingItem {
                handle: "d3~9f2c.s0".into(),
                title: "本纪第一".into(),
                level: 1,
                chars: 1_204,
            }],
            next: None,
        });
        assert_eq!(
            compact(&view),
            r#"{"items":[["d3~9f2c.s0","本纪第一",1,1204]]}"#
        );
    }

    #[test]
    fn search_view_omits_empty_sections_and_keeps_the_hit_pairs() {
        let view = SearchView::from(SearchReadingResult {
            total: 1,
            sections: Vec::new(),
            hits: vec![SearchReadingHit {
                handle: "d3~9f2c.s1.p2.3".into(),
                snippet: "寶玉".into(),
                kind: SearchCandidateKind::Sentence,
            }],
            relaxed: false,
        });
        assert_eq!(
            compact(&view),
            r#"{"total":1,"hits":[["d3~9f2c.s1.p2.3","寶玉","sentence"]]}"#
        );

        // A relaxed answer says so; a strict one carries no flag at all.
        let view = SearchView::from(SearchReadingResult {
            total: 1,
            sections: Vec::new(),
            hits: vec![SearchReadingHit {
                handle: "d3~9f2c.s1.p2.3".into(),
                snippet: "寶玉".into(),
                kind: SearchCandidateKind::Sentence,
            }],
            relaxed: true,
        });
        assert_eq!(
            compact(&view),
            r#"{"total":1,"hits":[["d3~9f2c.s1.p2.3","寶玉","sentence"]],"relaxed":true}"#
        );
    }

    #[test]
    fn cite_view_omits_the_locator_of_a_document_handle_but_keeps_identity() {
        let view = CiteView::from(CiteReadingResult {
            items: vec![CiteReadingItem {
                at: "d3~9f2c".into(),
                locator: None,
                effective_kind: None,
                degradation: None,
                source_position: None,
                page: None,
                document_id: "doc:alpha".into(),
                content_hash: "sha256:raw".into(),
                normalized_document_hash: "sha256:norm".into(),
            }],
        });
        let text = compact(&view);
        assert!(
            !text.contains("locator"),
            "a document handle has no locator"
        );
        assert!(text.contains(r#""id":"doc:alpha""#));
        assert!(text.contains(r#""content_hash":"sha256:raw""#));
        assert!(text.contains(r#""normalized_document_hash":"sha256:norm""#));
    }
}
