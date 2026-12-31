//! Knowledge v20 ingestion store coverage: deterministic chunking (boundaries / overlap /
//! UTF-8 multibyte / offsets / headings), atomic re-ingest, ingest job lifecycle and failure
//! retry, cascade cleanup, chunk search (LIKE / FTS5 / hybrid, Chinese fallback, phrases,
//! wildcard literals), scope isolation and fail-closed corruption handling. SQLite databases
//! live in temporary directories; nothing here touches the network or real user data.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_INGEST_STATUS_FAILED,
    KNOWLEDGE_INGEST_STATUS_SUCCEEDED, KnowledgeDocument, KnowledgeIngestContent, KnowledgeOwner,
    KnowledgeSearchMode, NewKnowledgeBase, NewKnowledgeDocument, SCHEMA_VERSION, SqliteStore,
    StoreError, chunk_knowledge_content, is_unsupported_binary_filename,
    is_unsupported_binary_format, looks_like_binary_document,
};
use rusqlite::Connection;

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "chiron-store-knowledge-ingest-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("store.sqlite3");
        Self { dir, path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn owner(id: &str, tenant_id: i64) -> KnowledgeOwner {
    KnowledgeOwner::new(id, tenant_id)
}

fn create_doc(
    store: &SqliteStore,
    owner: &KnowledgeOwner,
    kb_id: &str,
    title: &str,
    content: &str,
) -> KnowledgeDocument {
    store
        .create_knowledge_document(owner, kb_id, NewKnowledgeDocument::new(title, content))
        .expect("create document")
        .expect("knowledge base exists")
}

fn seed_doc(
    store: &SqliteStore,
    owner: &KnowledgeOwner,
    name: &str,
    title: &str,
    content: &str,
) -> KnowledgeDocument {
    let kb = store
        .create_knowledge_base(owner, NewKnowledgeBase::new(name))
        .expect("create knowledge base");
    create_doc(store, owner, &kb.id, title, content)
}

fn ingest(
    store: &SqliteStore,
    owner: &KnowledgeOwner,
    doc_id: &str,
) -> chiron_store::KnowledgeIngestJob {
    store
        .ingest_knowledge_document(owner, doc_id, None)
        .expect("ingest must not fail")
        .expect("document exists")
}

fn chunks(
    store: &SqliteStore,
    owner: &KnowledgeOwner,
    doc_id: &str,
) -> Vec<chiron_store::KnowledgeChunk> {
    store
        .list_knowledge_chunks(owner, doc_id, 100, 0)
        .expect("list chunks")
        .expect("document exists")
        .items
}

fn long_document() -> String {
    let mut content = String::from("# Retrieval handbook\n\n");
    for section in 0..6 {
        content.push_str(&format!(
            "## Section {section}\n\nalpha beta gamma section {section}. 知识库检索系统用于真实分块与检索。\n\
             The quick brown fox jumps over the lazy dog while machine learning evolves. \
             This paragraph repeats enough words to cross one chunk boundary cleanly. \
             Extra filler sentences keep the document realistic and long enough. ",
        ));
        content.push_str(&"lorem ipsum dolor sit amet ".repeat(8));
        content.push_str("\n\n");
    }
    content.push_str("## Final section\n\nfinal unique-token 知识库 appears here.\n");
    content
}

// ---------------------------------------------------------------------------
// chunking
// ---------------------------------------------------------------------------

#[test]
fn chunking_is_deterministic_and_offsets_reconstruct_the_original() {
    let content = "# 标题\n\n第一段：知识库检索🚀 alpha beta。\n\n第二段 with mixed 中文 and ASCII café naïve.\n\
                   \n## Second heading\n\nAnother paragraph that is long enough to be split at a natural boundary. \
                   It keeps going with more words to make the window exceed its limit comfortably.";
    let chars: Vec<char> = content.chars().collect();
    let first = chunk_knowledge_content(content, 40, 12).expect("chunk");
    let second = chunk_knowledge_content(content, 40, 12).expect("chunk again");
    assert_eq!(first, second, "chunking must be deterministic");
    assert!(
        first.len() > 2,
        "expected multiple chunks, got {}",
        first.len()
    );

    for (index, chunk) in first.iter().enumerate() {
        assert!(!chunk.content.trim().is_empty(), "chunk {index} is blank");
        assert!(
            chunk.char_count as usize <= 40,
            "chunk {index} exceeds max chars"
        );
        assert_eq!(chunk.char_count as usize, chunk.content.chars().count());
        assert_eq!(chunk.byte_count as usize, chunk.content.len());
        // 字符偏移精确还原
        let start = chunk.char_offset as usize;
        let end = start + chunk.char_count as usize;
        let restored_char: String = chars[start..end].iter().collect();
        assert_eq!(
            restored_char, chunk.content,
            "char offsets reconstruct chunk {index}"
        );
        // 字节偏移精确还原（UTF-8 多字节安全）
        let byte_start = chunk.byte_offset as usize;
        let byte_end = byte_start + chunk.byte_count as usize;
        assert_eq!(
            &content[byte_start..byte_end],
            chunk.content,
            "byte offsets reconstruct chunk {index}"
        );
    }
    assert_eq!(first[0].char_offset, 0);
    assert_eq!(first[0].byte_offset, 0);
    for pair in first.windows(2) {
        assert!(
            pair[1].char_offset > pair[0].char_offset,
            "chunk starts must strictly advance: {:?}",
            (pair[0].char_offset, pair[1].char_offset)
        );
        assert!(
            pair[1].char_offset < pair[0].char_offset + pair[0].char_count,
            "adjacent chunks must overlap when the next start is before the previous end"
        );
    }
    assert_eq!(first[0].heading.as_deref(), Some("标题"));
    assert_eq!(first[1].heading.as_deref(), Some("标题"));
    let second_heading = first
        .iter()
        .find(|chunk| chunk.heading.as_deref() == Some("Second heading"));
    assert!(
        second_heading.is_some(),
        "later chunks must carry the newer markdown heading"
    );
    // 每个 chunk 的内容指纹稳定且为 16 位十六进制
    for chunk in &first {
        assert_eq!(chunk.content_hash.len(), 16);
        assert!(chunk.content_hash.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}

#[test]
fn chunking_hard_splits_with_exact_overlap_and_handles_edge_cases() {
    // 无自然边界的 ASCII：硬切且重叠精确等于 overlap_chars
    let ascii = "abcdefghij".repeat(5); // 50 chars
    let chunks = chunk_knowledge_content(&ascii, 10, 3).expect("hard chunk");
    assert_eq!(
        chunks.len(),
        7,
        "50 chars with max 10 / overlap 3, last chunk ends at 50"
    );
    assert_eq!(
        chunks
            .last()
            .map(|chunk| chunk.char_offset + chunk.char_count),
        Some(50),
        "the final chunk must reach the end of the document"
    );
    for (index, chunk) in chunks.iter().enumerate() {
        assert!(chunk.char_count as usize <= 10);
        assert_eq!(chunk.char_count as usize, chunk.content.chars().count());
        assert_eq!(chunk.byte_count, chunk.char_count);
        if let Some(previous) = index.checked_sub(1).map(|i| &chunks[i]) {
            assert_eq!(
                chunk.char_offset,
                previous.char_offset + previous.char_count - 3,
                "overlap must be exactly 3 chars"
            );
            assert_eq!(
                chunk.byte_offset,
                previous.byte_offset + previous.byte_count - 3
            );
        }
    }

    // 短于上限：单个 chunk，偏移为 0
    let short = chunk_knowledge_content("héllo🚀", 800, 100).expect("short chunk");
    assert_eq!(short.len(), 1);
    assert_eq!(short[0].char_offset, 0);
    assert_eq!(short[0].char_count, 6);
    assert_eq!(short[0].byte_count, "héllo🚀".len() as u32);

    // 恰好等于上限：单个 chunk，不需要重叠
    let exact = "a".repeat(20);
    let single = chunk_knowledge_content(&exact, 20, 5).expect("exact");
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].char_count, 20);

    // 多字节边界附近硬切：不会把字符切成两半，偏移仍可还原
    let multibyte = "知识库检索系统🚀".repeat(20);
    let chars: Vec<char> = multibyte.chars().collect();
    let split = chunk_knowledge_content(&multibyte, 7, 2).expect("multibyte");
    assert!(split.len() > 1);
    for chunk in &split {
        assert!(chunk.char_count as usize <= 7);
        let start = chunk.char_offset as usize;
        let restored: String = chars[start..start + chunk.char_count as usize]
            .iter()
            .collect();
        assert_eq!(restored, chunk.content);
        assert_eq!(
            &multibyte[chunk.byte_offset as usize..(chunk.byte_offset + chunk.byte_count) as usize],
            chunk.content
        );
    }

    // 没有 Markdown 标题时为 None
    assert_eq!(chunks[0].heading, None);

    // 超长（> 32 KiB）与空 / 纯空白被拒绝
    let oversized = "a".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES + 1);
    assert!(matches!(
        chunk_knowledge_content(&oversized, 800, 100),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        chunk_knowledge_content("   \n\t ", 800, 100),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        chunk_knowledge_content("", 800, 100),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        chunk_knowledge_content("abc", 0, 0),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        chunk_knowledge_content("abc", 10, 10),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        chunk_knowledge_content("bad\0text", 10, 2),
        Err(StoreError::InvalidInput(_))
    ));

    // 32 KiB 上限内的最长文档仍能分块
    let longest = "word ".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES / 5);
    let capped = chunk_knowledge_content(&longest, 800, 100).expect("longest");
    assert!(capped.len() > 1);
    assert!(capped.iter().all(|chunk| chunk.char_count as usize <= 800));
}

#[test]
fn unsupported_binary_formats_are_recognized_honestly() {
    for format in ["pdf", "PDF", "docx", " .XLSX ", "ppt", "binary"] {
        assert!(is_unsupported_binary_format(format), "{format}");
    }
    for format in ["text", "markdown", "json", "md"] {
        assert!(!is_unsupported_binary_format(format), "{format}");
    }
    assert!(is_unsupported_binary_filename("Report.PDF"));
    assert!(is_unsupported_binary_filename("notes.docx"));
    assert!(!is_unsupported_binary_filename("notes.md"));
    assert!(!is_unsupported_binary_filename("plain"));
    assert!(looks_like_binary_document("%PDF-1.7 binary"));
    assert!(looks_like_binary_document("PK\u{3}\u{4} zipped"));
    assert!(looks_like_binary_document("has\0nul"));
    assert!(!looks_like_binary_document("普通 UTF-8 文本"));
}

// ---------------------------------------------------------------------------
// ingest jobs / persistence
// ---------------------------------------------------------------------------

#[test]
fn ingest_persists_chunks_replaces_them_atomically_and_supports_text_uploads() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let content = long_document();
    let doc = seed_doc(&store, &alice, "Handbook", "Retrieval handbook", &content);

    // 未摄取前没有 chunks、没有任务
    assert!(
        store
            .latest_knowledge_ingest_job(&alice, &doc.summary.id)
            .expect("latest job")
            .is_none()
    );
    assert_eq!(chunks(&store, &alice, &doc.summary.id).len(), 0);

    let first_job = ingest(&store, &alice, &doc.summary.id);
    assert_eq!(first_job.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    assert_eq!(first_job.document_id, doc.summary.id);
    assert_eq!(first_job.kb_id, doc.summary.kb_id);
    assert_eq!(first_job.progress, 100);
    assert!(first_job.total_chunks > 1);
    assert_eq!(first_job.processed_chunks, first_job.total_chunks);
    assert!(first_job.error.is_none());
    assert!(first_job.started_at.is_some());
    assert!(first_job.finished_at.is_some());
    assert!(first_job.finished_at >= first_job.started_at);

    let stored = chunks(&store, &alice, &doc.summary.id);
    assert_eq!(stored.len(), first_job.total_chunks as usize);
    let chars: Vec<char> = content.chars().collect();
    for (index, chunk) in stored.iter().enumerate() {
        assert_eq!(chunk.chunk_index as usize, index);
        assert_eq!(chunk.document_id, doc.summary.id);
        assert_eq!(chunk.kb_id, doc.summary.kb_id);
        assert!(chunk.char_count as usize <= 800);
        let start = chunk.char_offset as usize;
        let restored: String = chars[start..start + chunk.char_count as usize]
            .iter()
            .collect();
        assert_eq!(restored, chunk.content);
        assert_eq!(
            &doc.content
                [chunk.byte_offset as usize..(chunk.byte_offset + chunk.byte_count) as usize],
            chunk.content
        );
    }
    // 真实内容都能被找回（不是假 chunk）
    assert!(
        stored
            .iter()
            .any(|chunk| chunk.content.contains("知识库检索系统"))
    );
    assert!(stored[0].heading.as_deref() == Some("Retrieval handbook"));

    // 分页（chunk_index 升序）
    let page = store
        .list_knowledge_chunks(&alice, &doc.summary.id, 1, 1)
        .expect("page")
        .expect("doc");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].chunk_index, 1);
    assert_eq!(page.total, stored.len() as u64);
    assert_eq!(page.limit, 1);
    assert_eq!(page.offset, 1);
    assert!(page.has_more());
    assert!(matches!(
        store.list_knowledge_chunks(&alice, &doc.summary.id, 0, 0),
        Err(StoreError::InvalidInput(_))
    ));

    // 重复摄取 = 原子替换全部 chunks；任务历史保留（新任务 id 不同）
    let first_ids: Vec<String> = stored.iter().map(|chunk| chunk.id.clone()).collect();
    let second_job = ingest(&store, &alice, &doc.summary.id);
    assert_ne!(second_job.id, first_job.id);
    assert_eq!(second_job.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    let replaced = chunks(&store, &alice, &doc.summary.id);
    assert_eq!(replaced.len(), stored.len());
    assert!(
        replaced.iter().all(|chunk| !first_ids.contains(&chunk.id)),
        "re-ingest must replace old chunks, not append"
    );
    assert_eq!(
        store
            .get_knowledge_ingest_job(&alice, &first_job.id)
            .expect("old job lookup")
            .expect("old job kept")
            .status,
        KNOWLEDGE_INGEST_STATUS_SUCCEEDED
    );
    assert_eq!(
        store
            .latest_knowledge_ingest_job(&alice, &doc.summary.id)
            .expect("latest")
            .expect("exists")
            .id,
        second_job.id
    );

    // 上传文本：json 按纯文本分块并落库为 text；正文与 chunks 一起更新
    let uploaded = "{\n  \"title\": \"uploaded json\",\n  \"note\": \"json is chunked as plain text with alpha beta\"\n}";
    let job = store
        .ingest_knowledge_document(
            &alice,
            &doc.summary.id,
            Some(KnowledgeIngestContent {
                content: uploaded.to_owned(),
                format: Some("json".to_owned()),
            }),
        )
        .expect("upload ingest")
        .expect("doc");
    assert_eq!(job.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    let updated = store
        .get_knowledge_document(&alice, &doc.summary.kb_id, &doc.summary.id)
        .expect("get doc")
        .expect("doc exists");
    assert_eq!(updated.content, uploaded);
    assert_eq!(updated.summary.format, "text");
    assert_eq!(job.total_chunks, 1);
    let uploaded_chunks = chunks(&store, &alice, &doc.summary.id);
    assert_eq!(uploaded_chunks.len(), 1);
    assert_eq!(uploaded_chunks[0].content, uploaded);
    assert_eq!(uploaded_chunks[0].char_offset, 0);

    // markdown 上传更新 format
    let job = store
        .ingest_knowledge_document(
            &alice,
            &doc.summary.id,
            Some(KnowledgeIngestContent {
                content: "# Markdown upload\n\nsome markdown body".to_owned(),
                format: Some("markdown".to_owned()),
            }),
        )
        .expect("markdown ingest")
        .expect("doc");
    assert_eq!(job.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    assert_eq!(
        store
            .get_knowledge_document(&alice, &doc.summary.kb_id, &doc.summary.id)
            .expect("get doc")
            .expect("doc exists")
            .summary
            .format,
        "markdown"
    );
    assert_eq!(
        chunks(&store, &alice, &doc.summary.id)[0]
            .heading
            .as_deref(),
        Some("Markdown upload")
    );
}

#[test]
fn ingest_validation_failures_never_create_jobs_or_chunks() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let doc = seed_doc(&store, &alice, "KB", "Doc", "original alpha content");
    ingest(&store, &alice, &doc.summary.id);
    let before = chunks(&store, &alice, &doc.summary.id);
    let latest_before = store
        .latest_knowledge_ingest_job(&alice, &doc.summary.id)
        .expect("latest")
        .expect("exists");

    for upload in [
        KnowledgeIngestContent {
            content: "pdf bytes".to_owned(),
            format: Some("pdf".to_owned()),
        },
        KnowledgeIngestContent {
            content: "docx bytes".to_owned(),
            format: Some("DOCX".to_owned()),
        },
        KnowledgeIngestContent {
            content: "   \n".to_owned(),
            format: Some("text".to_owned()),
        },
        KnowledgeIngestContent {
            content: "bad\0content".to_owned(),
            format: Some("text".to_owned()),
        },
        KnowledgeIngestContent {
            content: "a".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES + 1),
            format: Some("text".to_owned()),
        },
        KnowledgeIngestContent {
            content: "plain".to_owned(),
            format: Some("html".to_owned()),
        },
    ] {
        let result = store.ingest_knowledge_document(&alice, &doc.summary.id, Some(upload));
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "invalid upload must be rejected: {result:?}"
        );
    }
    // 非法请求不创建任务，也不动旧 chunks / 旧正文
    let latest_after = store
        .latest_knowledge_ingest_job(&alice, &doc.summary.id)
        .expect("latest")
        .expect("exists");
    assert_eq!(
        latest_after.id, latest_before.id,
        "invalid input must not create a job"
    );
    assert_eq!(chunks(&store, &alice, &doc.summary.id), before);
    let unchanged = store
        .get_knowledge_document(&alice, &doc.summary.kb_id, &doc.summary.id)
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.content, "original alpha content");

    // 不存在的文档 / 他人文档：不创建任何东西
    assert!(
        store
            .ingest_knowledge_document(&alice, "doc_missing", None)
            .expect("missing doc")
            .is_none()
    );
    assert!(
        store
            .latest_knowledge_ingest_job(&alice, "doc_missing")
            .expect("missing doc job")
            .is_none()
    );
    assert!(
        store
            .list_knowledge_chunks(&alice, "doc_missing", 20, 0)
            .expect("missing doc chunks")
            .is_none()
    );
}

#[test]
fn ingest_failure_marks_the_job_failed_rolls_back_and_can_be_retried() {
    let db = TempDb::new("retry");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let doc = seed_doc(
        &store,
        &alice,
        "KB",
        "Doc",
        "OLD-ONLY stable content for rollback",
    );
    let first = ingest(&store, &alice, &doc.summary.id);
    assert_eq!(first.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    let old_chunks = chunks(&store, &alice, &doc.summary.id);
    assert_eq!(old_chunks.len(), 1);
    assert!(old_chunks[0].content.contains("OLD-ONLY"));

    // 用第二个连接装一个失败触发器：任何包含 FAILME 的 chunk 插入都会被中止。
    let raw = Connection::open(db.path()).expect("open raw connection");
    raw.execute_batch(
        "CREATE TRIGGER test_fail_chunk BEFORE INSERT ON knowledge_chunks
         WHEN NEW.content LIKE '%FAILME%'
         BEGIN SELECT RAISE(ABORT, 'forced chunk failure'); END;",
    )
    .expect("install failure trigger");

    // 失败的第一次摄取（先更新正文，再删旧 chunks，再插入时失败）
    let error = store
        .ingest_knowledge_document(
            &alice,
            &doc.summary.id,
            Some(KnowledgeIngestContent {
                content: "FAILME new content that must not persist".to_owned(),
                format: Some("markdown".to_owned()),
            }),
        )
        .expect_err("forced failure must surface");
    assert!(
        matches!(error, StoreError::Sqlite(_)),
        "unexpected error: {error:?}"
    );

    let failed = store
        .latest_knowledge_ingest_job(&alice, &doc.summary.id)
        .expect("latest job")
        .expect("failed job exists");
    assert_eq!(failed.status, KNOWLEDGE_INGEST_STATUS_FAILED);
    assert_eq!(failed.progress, 0);
    assert_eq!(failed.total_chunks, 0);
    assert_eq!(failed.processed_chunks, 0);
    assert!(failed.finished_at.is_some());
    assert!(failed.started_at.is_some());
    let message = failed.error.as_deref().unwrap_or("");
    // 固定的安全文案：不泄漏 SQL / 触发器 / 底层错误
    assert!(!message.is_empty());
    assert!(!message.contains("forced chunk failure"), "{message}");
    assert!(!message.contains("sqlite"), "{message}");
    assert!(!message.contains("INSERT"), "{message}");

    // 事务整体回滚：旧 chunks、旧正文、旧 format 全部保留，不残留半成品
    assert_eq!(chunks(&store, &alice, &doc.summary.id), old_chunks);
    let unchanged = store
        .get_knowledge_document(&alice, &doc.summary.kb_id, &doc.summary.id)
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.content, "OLD-ONLY stable content for rollback");
    assert_eq!(unchanged.summary.format, "markdown");

    // 新文档首次摄取失败时不残留任何 chunk
    let fresh = create_doc(
        &store,
        &alice,
        &doc.summary.kb_id,
        "Fresh",
        "fresh FAILME body",
    );
    assert!(
        store
            .ingest_knowledge_document(&alice, &fresh.summary.id, None)
            .is_err()
    );
    let fresh_chunks = store
        .list_knowledge_chunks(&alice, &fresh.summary.id, 20, 0)
        .expect("list")
        .expect("doc");
    assert_eq!(
        fresh_chunks.total, 0,
        "failed first ingest must not leave partial chunks"
    );
    let fresh_job = store
        .latest_knowledge_ingest_job(&alice, &fresh.summary.id)
        .expect("latest")
        .expect("failed job");
    assert_eq!(fresh_job.status, KNOWLEDGE_INGEST_STATUS_FAILED);

    // 移除故障后重试成功，替换为真实新 chunks
    raw.execute_batch("DROP TRIGGER test_fail_chunk;")
        .expect("drop failure trigger");
    let retried = store
        .ingest_knowledge_document(
            &alice,
            &doc.summary.id,
            Some(KnowledgeIngestContent {
                content: "NEW content after retry with alpha".to_owned(),
                format: Some("markdown".to_owned()),
            }),
        )
        .expect("retry")
        .expect("doc");
    assert_eq!(retried.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    assert!(retried.error.is_none());
    let new_chunks = chunks(&store, &alice, &doc.summary.id);
    assert_eq!(new_chunks.len(), 1);
    assert!(new_chunks[0].content.contains("NEW content after retry"));
    assert!(
        store
            .ingest_knowledge_document(&alice, &fresh.summary.id, None)
            .expect("retry fresh")
            .expect("doc")
            .status
            == KNOWLEDGE_INGEST_STATUS_SUCCEEDED
    );
}

// ---------------------------------------------------------------------------
// cascade / scope
// ---------------------------------------------------------------------------

#[test]
fn deleting_documents_and_bases_cleans_up_chunks_jobs_and_the_fts_index() {
    let db = TempDb::new("cascade");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let kb = store
        .create_knowledge_base(&alice, NewKnowledgeBase::new("KB"))
        .expect("kb");
    let doc = create_doc(
        &store,
        &alice,
        &kb.id,
        "Doc",
        "cascade-token alpha beta content",
    );
    let other = create_doc(
        &store,
        &alice,
        &kb.id,
        "Other",
        "second cascade-token document",
    );
    let job = ingest(&store, &alice, &doc.summary.id);
    let other_job = ingest(&store, &alice, &other.summary.id);
    assert_eq!(chunks(&store, &alice, &doc.summary.id).len(), 1);
    assert_eq!(chunks(&store, &alice, &other.summary.id).len(), 1);

    // 删除单个文档：chunks 与 jobs 级联清理，任务 id 也查不到
    assert!(
        store
            .delete_knowledge_document(&alice, &kb.id, &doc.summary.id)
            .expect("delete doc")
    );
    assert!(
        store
            .list_knowledge_chunks(&alice, &doc.summary.id, 20, 0)
            .expect("list gone")
            .is_none()
    );
    assert!(
        store
            .get_knowledge_ingest_job(&alice, &job.id)
            .expect("job gone")
            .is_none()
    );
    let page = store
        .search_knowledge_chunks(
            &alice,
            "cascade-token",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("no kb filter");
    assert_eq!(page.total, 1, "deleted document must not be searchable");
    assert_eq!(page.items[0].document_id, other.summary.id);
    // 另一篇文档未被误删
    assert_eq!(chunks(&store, &alice, &other.summary.id).len(), 1);

    // 删除知识库：剩余文档的 chunks / jobs 全部级联清理
    assert!(
        store
            .delete_knowledge_base(&alice, &kb.id)
            .expect("delete kb")
    );
    assert!(
        store
            .get_knowledge_ingest_job(&alice, &other_job.id)
            .expect("job gone")
            .is_none()
    );
    let page = store
        .search_knowledge_chunks(
            &alice,
            "cascade-token",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("no kb filter");
    assert_eq!(page.total, 0);

    // FTS 索引随级联删除同步清理（integrity-check 会校验外部内容表一致性）
    if store.knowledge_fts_available().expect("fts probe") {
        let raw = Connection::open(db.path()).expect("raw");
        let chunk_count: i64 = raw
            .query_row("SELECT COUNT(*) FROM knowledge_chunks", [], |row| {
                row.get(0)
            })
            .expect("chunk count");
        assert_eq!(chunk_count, 0);
        raw.execute_batch(
            "INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('integrity-check');",
        )
        .expect("FTS index must stay in sync after cascades");
    }
}

#[test]
fn chunks_and_jobs_are_isolated_by_user_and_tenant() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let carol = owner("alice", 2); // 同用户名、不同租户
    let doc = seed_doc(
        &store,
        &alice,
        "KB",
        "Alice secret title",
        "alice-secret-token content",
    );
    let job = ingest(&store, &alice, &doc.summary.id);
    assert_eq!(chunks(&store, &alice, &doc.summary.id).len(), 1);

    for stranger in [&bob, &carol] {
        assert!(
            store
                .list_knowledge_chunks(stranger, &doc.summary.id, 20, 0)
                .expect("list")
                .is_none(),
            "chunks must not leak to another user / tenant"
        );
        assert!(
            store
                .get_knowledge_ingest_job(stranger, &job.id)
                .expect("job")
                .is_none()
        );
        assert!(
            store
                .latest_knowledge_ingest_job(stranger, &doc.summary.id)
                .expect("latest")
                .is_none()
        );
        assert!(
            store
                .ingest_knowledge_document(stranger, &doc.summary.id, None)
                .expect("ingest")
                .is_none(),
            "strangers must not trigger ingest on someone else's document"
        );
        for mode in [
            KnowledgeSearchMode::Keyword,
            KnowledgeSearchMode::Chunk,
            KnowledgeSearchMode::Hybrid,
        ] {
            let page = store
                .search_knowledge_chunks(stranger, "alice-secret-token", None, None, mode, 20, 0)
                .expect("search")
                .expect("no kb filter");
            assert_eq!(
                page.total, 0,
                "chunk search must not leak across scopes ({mode:?})"
            );
            // 显式指定他人 kb / doc 一律按不存在处理（None -> 404）
            assert!(
                store
                    .search_knowledge_chunks(
                        stranger,
                        "alice-secret-token",
                        Some(&doc.summary.kb_id),
                        None,
                        mode,
                        20,
                        0
                    )
                    .expect("search kb")
                    .is_none()
            );
            assert!(
                store
                    .search_knowledge_chunks(
                        stranger,
                        "alice-secret-token",
                        None,
                        Some(&doc.summary.id),
                        mode,
                        20,
                        0
                    )
                    .expect("search doc")
                    .is_none()
            );
        }
        // 唯一标题 / 内容不会出现在任何结果里
        let response = serde_json::to_string(
            &store
                .search_knowledge_chunks(
                    stranger,
                    "Alice",
                    None,
                    None,
                    KnowledgeSearchMode::Keyword,
                    20,
                    0,
                )
                .expect("search title")
                .expect("page"),
        )
        .expect("serialize");
        assert!(!response.contains("Alice secret title"), "{response}");
    }
    // 所有者自己仍能检索到
    let own = store
        .search_knowledge_chunks(
            &alice,
            "alice-secret-token",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("own search")
        .expect("page");
    assert_eq!(own.total, 1);
    assert_eq!(own.items[0].title, "Alice secret title");
}

// ---------------------------------------------------------------------------
// chunk search
// ---------------------------------------------------------------------------

#[test]
fn keyword_search_orders_by_occurrences_supports_phrases_wildcards_and_chinese() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let kb = store
        .create_knowledge_base(&alice, NewKnowledgeBase::new("KB"))
        .expect("kb");
    // doc_many 中 alpha 出现多次；doc_once 中只出现一次；doc_phrase 只有 "alpha beta" 相邻
    let many = create_doc(
        &store,
        &alice,
        &kb.id,
        "Many",
        "alpha alpha alpha beta appears three times in this first chunk.",
    );
    let once = create_doc(
        &store,
        &alice,
        &kb.id,
        "Once",
        "only a single alpha here alongside gamma.",
    );
    let phrase = create_doc(
        &store,
        &alice,
        &kb.id,
        "Phrase",
        "alpha beta are adjacent but this text has no extra alpha.",
    );
    let chinese = create_doc(
        &store,
        &alice,
        &kb.id,
        "中文",
        "知识库检索系统用于真实分块，支持中文关键词检索。",
    );
    let literal = create_doc(
        &store,
        &alice,
        &kb.id,
        "Literal",
        "progress is 100% done and this has under_score too",
    );
    for doc in [&many, &once, &phrase, &chinese, &literal] {
        let job = ingest(&store, &alice, &doc.summary.id);
        assert_eq!(job.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    }

    // 关键词 LIKE：按出现次数降序（many 的 alpha 出现 4 次）
    let page = store
        .search_knowledge_chunks(
            &alice,
            "alpha",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("page");
    assert_eq!(page.backend, "like");
    assert_eq!(page.mode, "keyword");
    assert_eq!(page.total, 3);
    assert_eq!(page.items[0].document_id, many.summary.id);
    assert_eq!(page.items[0].score, 3.0);
    assert_eq!(page.items[0].rank, 1);
    assert_eq!(page.items[1].rank, 2);
    assert!(page.items[1].score >= page.items[2].score);
    assert_eq!(page.query, "alpha");

    // 多词 = AND
    let page = store
        .search_knowledge_chunks(
            &alice,
            "alpha gamma",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("page");
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].document_id, once.summary.id);

    // 双引号短语：只匹配相邻的 "alpha beta"
    let page = store
        .search_knowledge_chunks(
            &alice,
            "\"alpha beta\"",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("page");
    assert_eq!(
        page.total, 2,
        "many and phrase both contain the adjacent phrase"
    );
    assert!(
        page.items
            .iter()
            .all(|hit| hit.document_id != once.summary.id)
    );

    // 中文按字面 LIKE 匹配；chunk / hybrid 模式对中文也诚实回退到 like
    for (mode, expected_backend) in [
        (KnowledgeSearchMode::Keyword, "like"),
        (KnowledgeSearchMode::Chunk, "like"),
        (KnowledgeSearchMode::Hybrid, "like"),
    ] {
        let page = store
            .search_knowledge_chunks(&alice, "知识库检索", None, None, mode, 20, 0)
            .expect("search chinese")
            .expect("page");
        assert_eq!(
            page.backend, expected_backend,
            "unsupported FTS tokenizer must fall back for Chinese"
        );
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].document_id, chinese.summary.id);
        assert_eq!(page.items[0].chunk_index, 0);
        assert_eq!(page.items[0].char_offset, 0);
        assert!(page.items[0].snippet.contains("知识库检索"));
    }

    // LIKE 通配符按字面匹配：% 和 _ 不展开
    let percent = store
        .search_knowledge_chunks(
            &alice,
            "100%",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search percent")
        .expect("page");
    assert_eq!(percent.total, 1);
    assert_eq!(percent.items[0].document_id, literal.summary.id);
    let underscore = store
        .search_knowledge_chunks(
            &alice,
            "under_score",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search underscore")
        .expect("page");
    assert_eq!(underscore.total, 1);
    assert_eq!(underscore.items[0].document_id, literal.summary.id);
    let wildcard = store
        .search_knowledge_chunks(&alice, "%", None, None, KnowledgeSearchMode::Keyword, 20, 0)
        .expect("search wildcard literal")
        .expect("page");
    assert_eq!(
        wildcard.total, 1,
        "bare % must match literally, not everything"
    );

    // 无结果 → 空页 total = 0
    let none = store
        .search_knowledge_chunks(
            &alice,
            "no-such-token-xyz",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search none")
        .expect("page");
    assert_eq!(none.total, 0);
    assert!(none.items.is_empty());
    assert!(!none.has_more());

    // 仅对已摄取 chunks 检索：未摄取文档的独有词在 chunk 级检索中查不到，
    // 但旧的文档级检索仍然能查到（保持向后兼容，不伪造 chunks）。
    let uningested = create_doc(
        &store,
        &alice,
        &kb.id,
        "Uningested",
        "only-in-uningested-document zeta",
    );
    let chunk_level = store
        .search_knowledge_chunks(
            &alice,
            "zeta",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("page");
    assert_eq!(chunk_level.total, 0);
    let legacy = store
        .search_knowledge_documents(&alice, "zeta", Some(&kb.id), 20, 0)
        .expect("legacy search")
        .expect("kb exists");
    assert_eq!(legacy.total, 1);
    assert_eq!(legacy.items[0].document.id, uningested.summary.id);

    // 非法查询 / 分页
    let too_long = "x".repeat(201);
    for bad in [
        "",
        "   ",
        too_long.as_str(),
        "one two three four five six seven eight nine",
    ] {
        assert!(
            matches!(
                store.search_knowledge_chunks(
                    &alice,
                    bad,
                    None,
                    None,
                    KnowledgeSearchMode::Keyword,
                    20,
                    0
                ),
                Err(StoreError::InvalidInput(_))
            ),
            "query must be rejected: {bad:?}"
        );
    }
    assert!(matches!(
        store.search_knowledge_chunks(
            &alice,
            "\"unterminated",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.search_knowledge_chunks(
            &alice,
            "alpha",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            0,
            0
        ),
        Err(StoreError::InvalidInput(_))
    ));
    // 越界 offset 返回空页而不是错误
    let beyond = store
        .search_knowledge_chunks(
            &alice,
            "alpha",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            1000,
        )
        .expect("beyond")
        .expect("page");
    assert!(beyond.items.is_empty());
    assert_eq!(beyond.total, 3);
}

#[test]
fn fts5_and_hybrid_modes_use_the_real_backend_or_fall_back_honestly() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let kb = store
        .create_knowledge_base(&alice, NewKnowledgeBase::new("KB"))
        .expect("kb");
    let doc = create_doc(
        &store,
        &alice,
        &kb.id,
        "Search",
        "machine learning powers retrieval and machine learning improves ranking. \
         Another paragraph mentions learning alone and powers nothing else. \
         知识库检索 covers Chinese content.",
    );
    ingest(&store, &alice, &doc.summary.id);

    let fts_available = store.knowledge_fts_available().expect("fts probe");
    // chunk 模式：ASCII 走 FTS5（若可用），中文回退 LIKE
    let page = store
        .search_knowledge_chunks(
            &alice,
            "machine",
            None,
            None,
            KnowledgeSearchMode::Chunk,
            20,
            0,
        )
        .expect("chunk search")
        .expect("page");
    assert_eq!(page.mode, "chunk");
    assert_eq!(page.backend, if fts_available { "fts5" } else { "like" });
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].document_id, doc.summary.id);
    assert_eq!(
        page.items[0].char_offset, 0,
        "chunk offset must be the real chunk start"
    );
    assert!(
        page.items[0].score > 0.0,
        "score must be positive for a real match"
    );

    // 短语 + 多词（AND）在 FTS5 下也能工作
    let phrase = store
        .search_knowledge_chunks(
            &alice,
            "\"machine learning\"",
            None,
            None,
            KnowledgeSearchMode::Chunk,
            20,
            0,
        )
        .expect("phrase search")
        .expect("page");
    assert_eq!(phrase.total, 1);
    let both = store
        .search_knowledge_chunks(
            &alice,
            "machine ranking",
            None,
            None,
            KnowledgeSearchMode::Chunk,
            20,
            0,
        )
        .expect("multi term")
        .expect("page");
    assert_eq!(both.total, 1);
    let missing = store
        .search_knowledge_chunks(
            &alice,
            "machine unicorn",
            None,
            None,
            KnowledgeSearchMode::Chunk,
            20,
            0,
        )
        .expect("multi term missing")
        .expect("page");
    assert_eq!(missing.total, 0);

    // hybrid：FTS5 可用时两路融合，否则仅 LIKE
    let hybrid = store
        .search_knowledge_chunks(
            &alice,
            "learning",
            None,
            None,
            KnowledgeSearchMode::Hybrid,
            20,
            0,
        )
        .expect("hybrid")
        .expect("page");
    assert_eq!(hybrid.mode, "hybrid");
    assert_eq!(
        hybrid.backend,
        if fts_available { "fts5+like" } else { "like" }
    );
    assert_eq!(hybrid.total, 1);
    assert_eq!(hybrid.items.len(), 1);
    assert!(hybrid.items[0].score > 0.0);
    assert_eq!(hybrid.items[0].rank, 1);

    // hybrid 中文：FTS 对中文弱，诚实回退到 LIKE
    let hybrid_cn = store
        .search_knowledge_chunks(
            &alice,
            "知识库",
            None,
            None,
            KnowledgeSearchMode::Hybrid,
            20,
            0,
        )
        .expect("hybrid cn")
        .expect("page");
    assert_eq!(hybrid_cn.backend, "like");
    assert_eq!(hybrid_cn.total, 1);
    assert_eq!(hybrid_cn.items[0].document_id, doc.summary.id);

    // LIKE 引擎的 hybrid 回退在禁用 FTS 时同样可用（这里用 keyword 模式验证同一 LIKE 路径）
    let keyword = store
        .search_knowledge_chunks(
            &alice,
            "learning",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("keyword")
        .expect("page");
    assert_eq!(keyword.backend, "like");
    assert_eq!(keyword.total, 1);

    // 分页：total 不随页变化，rank 连续
    let paged = store
        .search_knowledge_chunks(
            &alice,
            "learning",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            1,
            0,
        )
        .expect("paged")
        .expect("page");
    assert_eq!(paged.total, 1);
    assert_eq!(paged.items[0].rank, 1);
    assert!(!paged.has_more());

    // 过滤：kb_id / doc_id 限定；不属于当前 owner 的 id 返回 None
    let scoped = store
        .search_knowledge_chunks(
            &alice,
            "machine",
            Some(&kb.id),
            Some(&doc.summary.id),
            KnowledgeSearchMode::Chunk,
            20,
            0,
        )
        .expect("scoped")
        .expect("scoped page");
    assert_eq!(scoped.total, 1);
    assert!(
        store
            .search_knowledge_chunks(
                &alice,
                "machine",
                Some("kb_missing"),
                None,
                KnowledgeSearchMode::Keyword,
                20,
                0
            )
            .expect("missing kb")
            .is_none()
    );
    assert!(
        store
            .search_knowledge_chunks(
                &alice,
                "machine",
                None,
                Some("doc_missing"),
                KnowledgeSearchMode::Keyword,
                20,
                0
            )
            .expect("missing doc")
            .is_none()
    );
}

#[test]
fn corrupted_chunk_rows_fail_closed_instead_of_disappearing() {
    let db = TempDb::new("corrupt");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let doc = seed_doc(
        &store,
        &alice,
        "KB",
        "Doc",
        "honest content for corruption check",
    );
    ingest(&store, &alice, &doc.summary.id);

    // 绕过仓储写入一条内容指纹不匹配的 chunk（schema 只校验长度）：读取 / 检索必须报错而不是跳过。
    let raw = Connection::open(db.path()).expect("raw");
    raw.execute(
        "INSERT INTO knowledge_chunks
            (id, doc_id, kb_id, tenant_id, user_id, chunk_index, content, content_hash, char_count,
             byte_count, char_offset, byte_offset, heading, created_at)
         SELECT 'chk_corrupt', id, kb_id, tenant_id, user_id, 999, 'tampered', '0000000000000000',
                8, 8, 0, 0, NULL, created_at
         FROM knowledge_documents WHERE id = ?1",
        [doc.summary.id.as_str()],
    )
    .expect("insert corrupt chunk");

    assert!(matches!(
        store.list_knowledge_chunks(&alice, &doc.summary.id, 100, 0),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.search_knowledge_chunks(
            &alice,
            "tampered",
            None,
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0
        ),
        Err(StoreError::Sqlite(_))
    ));
}

// ---------------------------------------------------------------------------
// migration
// ---------------------------------------------------------------------------

#[test]
fn v20_migration_creates_ingest_tables_preserves_v19_data_and_is_idempotent() {
    let db = TempDb::new("migration");
    let store = SqliteStore::open(db.path()).expect("open store");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    let alice = owner("alice", 1);
    let kb = store
        .create_knowledge_base(&alice, NewKnowledgeBase::new("Survivor KB"))
        .expect("kb");
    let doc = create_doc(
        &store,
        &alice,
        &kb.id,
        "Survivor Doc",
        "pre-v20 content stays searchable",
    );
    ingest(&store, &alice, &doc.summary.id);
    let v20_chunks = chunks(&store, &alice, &doc.summary.id);
    assert!(!v20_chunks.is_empty());
    drop(store);

    // 模拟一个 v19 数据库：移除 v20 对象并回退版本号，保留 v8 的 KB / 文档数据。
    let raw = Connection::open(db.path()).expect("raw");
    raw.execute_batch(
        "DROP TABLE IF EXISTS knowledge_chunks_fts;
         DROP TABLE IF EXISTS knowledge_chunks;
         DROP TABLE IF EXISTS ingest_jobs;
         PRAGMA user_version = 19;",
    )
    .expect("downgrade to v19 shape");
    drop(raw);

    let store = SqliteStore::open(db.path()).expect("reopen");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    const {
        assert!(
            SCHEMA_VERSION >= 20,
            "this test requires the v20 knowledge ingest migration to be present"
        )
    };
    // 旧的 KB / 文档数据与 v19 时完全一致
    let base = store
        .get_knowledge_base(&alice, &kb.id)
        .expect("get base")
        .expect("kb survives");
    assert_eq!(base.name, "Survivor KB");
    let survived = store
        .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
        .expect("get doc")
        .expect("doc survives");
    assert_eq!(survived.content, "pre-v20 content stays searchable");
    // 迁移不伪造 chunks：升级后未重新摄取前为空
    assert_eq!(
        store
            .list_knowledge_chunks(&alice, &doc.summary.id, 20, 0)
            .expect("list")
            .expect("doc")
            .total,
        0
    );
    // 旧的文档级检索仍然可用
    assert_eq!(
        store
            .search_knowledge_documents(&alice, "pre-v20", Some(&kb.id), 20, 0)
            .expect("legacy search")
            .expect("kb")
            .total,
        1
    );
    // 显式重新摄取后可恢复 chunk 检索
    let job = ingest(&store, &alice, &doc.summary.id);
    assert_eq!(job.status, KNOWLEDGE_INGEST_STATUS_SUCCEEDED);
    let search = store
        .search_knowledge_chunks(
            &alice,
            "pre-v20",
            Some(&kb.id),
            None,
            KnowledgeSearchMode::Keyword,
            20,
            0,
        )
        .expect("search")
        .expect("page");
    assert_eq!(search.total, 1);

    // 重复迁移是无害空操作，数据与 chunks 保留
    for _ in 0..3 {
        assert_eq!(store.migrate().expect("migrate"), SCHEMA_VERSION);
    }
    assert_eq!(
        chunks(&store, &alice, &doc.summary.id).len(),
        search.total as usize
    );
    assert_eq!(
        store
            .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
            .expect("get")
            .expect("doc")
            .content,
        "pre-v20 content stays searchable"
    );
}
