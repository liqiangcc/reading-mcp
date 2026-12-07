# Reading MCP

> 面向 AI 的句子优先（sentence-first）文档阅读服务，通过 MCP 暴露。

Reading MCP 让 MCP Client / Agent 与用户读同一份文档：先发现来源、打开文档、看结构、搜索，
再按**句子**逐个读取 canonical normalized source；需要核对公式、图表、排版或 parser fidelity
时，从精确位置回到 identity-bound 的原始 PDF 页面。

它只提供可靠的文档上下文，不在内核里做总结、问答、笔记或通用 RAG。

## 七个 v2 Tool

当前 runtime 只暴露 v2 短句柄集合（`READING_MCP_TOOLS` 唯一合法取值是 `v2`，也是默认）：

```text
browse       已授权 roots / 目录下的文档发现
open         打开文件或 HTTPS 来源，返回短文档句柄
outline      按句柄列出章节树
search       在一本已打开的书内检索句子
read         按句柄顺序读取；默认一次一个句子
cite         返回完整 TextLocator（唯一的 provenance 来源）
source_view  把句柄对应的原始页面渲染成图片
```

典型调用顺序：

```text
browse → open → outline / search → read → （需要时）cite / source_view
```

- `open` 返回短句柄（形如 `d3~9f2c.s12.p4.2`），`outline` / `search` / `read` / `cite` /
  `source_view` 都用句柄推进，不需要重复传 locator。
- `read` 默认一次返回一个句子；`unit=paragraph`、`max_chars` 和 `back` 可以放大步长或回退。
  切不开的段落整段返回，并带 `kind=paragraph`。响应里的 `next` 是继续读取的句柄。
- `search` 的 hit 句柄可以直接交给 `read`，也可以交给 `source_view` 做视觉核对；不要复制
  snippet 重新搜索。
- 句柄绑定文档身份与切分版本。文档被重新摄取后，旧句柄返回 `stale_handle`；能证明旧文本现在
  在哪时，错误里带可直接执行的 `retry`，否则 fail closed。
- v1 的九个 Tool 已删除；部署仍设置 `READING_MCP_TOOLS=v1` 或 `both` 会拒绝启动。

## 安装与运行

需要 Rust stable（CI 使用 1.99.1）：

```bash
cargo build --release --locked --bin reading-mcp --bin reading-mcp-http
./target/release/reading-mcp          # stdio MCP
```

stdio MCP 配置示例：

```json
{
  "mcpServers": {
    "reading": {
      "command": "/absolute/path/to/reading-mcp"
    }
  }
}
```

本地文件默认关闭，只读显式授权的目录：

```bash
READING_MCP_LOCAL_ROOTS=/home/me/books:/home/me/docs ./target/release/reading-mcp
```

`open` 可直接使用 `browse` 返回的相对名称：相对名称按配置顺序在每个授权 root 下解析，不依赖服务进程的 working directory；本地来源不存在或不可读时返回不可重试的 `invalid_argument`。授权 root 与请求路径都会 canonicalize，目标必须位于显式 root 内。

需要远程 MCP Client 通过 HTTPS 访问时使用 HTTP binary（默认 `127.0.0.1:8787`，路径 `/mcp`，
Bearer Token 来自 `READING_MCP_HTTP_TOKEN`）：

```bash
export READING_MCP_HTTP_TOKEN="$(openssl rand -hex 32)"
./target/release/reading-mcp-http
```

所有环境变量、资源预算、auth profile、PDF layout 和 OCR 配置见
[Runtime Configuration](docs/runtime-configuration.md)。生产部署、打包与发布分别见
[Production deployment](docs/production-deployment.md)、[Package Protocol](docs/package-process.md)
和 [Release Protocol](docs/release-process.md)。

## 支持的格式

```text
Plain Text · Markdown · HTML · PDF · EPUB · DOCX · OpenAPI / Swagger JSON/YAML
```

GitHub README/Wiki、Javadoc、MkDocs、Docusaurus、GitBook 复用 Markdown/HTML parser；只有新的
文档格式才产生新的解析职责。可选 PDF 版面解析通过 `READING_MCP_PDF_LAYOUT_PYTHON` 显式启用
（见 [PDF layout 部署边界](docs/pdf-layout-deployment.md)），OCR 默认关闭。

## 设计要点

- **结构优先**：Section → Paragraph / Sentence，不把整篇文档默认切成固定字符块。
- **按需读取**：一次一个句子，用 `next` 推进，不整篇注入上下文。
- **统一身份**：`content_hash`、`normalized_document_hash`、切分版本和 `TextLocator` 让读取
  位置可追溯；`cite` 是唯一返回完整 locator 的 tool。
- **来源保真**：`source_view` 从原始 PDF bytes 渲染页面，不用 OCR 或 normalized text 重绘冒充。
- **安全默认**：HTTPS-only、SSRF scheme/host/DNS/IP 校验、每次 redirect 重新校验、响应体与
  解压大小上限、parser 超时、Source View 独立 worker 进程。
- **持久化**：SQLite 文档仓库与词法索引、PDF parsed cache；进程重启后句柄仍可直接使用。

## 文档

- [文档索引](docs/README.md)：`docs/` 下每个文件的一行说明，含设计笔记的当前状态。
- [开发指南](docs/development.md)：模块布局、版本常量与 bump 规则、CI/性能/摄取 gate、
  census 工具、测试和 PR checklist。
- [需求](docs/requirements.md)、[架构](docs/architecture.md)、[设计原则](docs/design-principles.md)。

## 当前非目标

浏览器式 PDF UI 与标注、批量截图或视觉结果替代 canonical text、JavaScript-heavy 页面渲染、
产品 API / OAuth 登录、公网多租户服务、通用 crawler、AI 总结问答、向量数据库 / 通用 RAG。
这些需要新的安全模型、来源 adapter 或产品层职责，不应塞进内核。
