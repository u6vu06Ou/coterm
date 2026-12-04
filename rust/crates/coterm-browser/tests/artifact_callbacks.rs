use std::{
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use coterm_browser::{
    BROWSER_SCREENSHOT_MAX_BYTES, BrowserActionErrorCode, BrowserActionTransport,
    BrowserArtifactAddRequest, BrowserArtifactFormat, BrowserArtifactHost,
    BrowserArtifactPathsRequest, BrowserArtifactRelatedRequest, BrowserArtifactSaveRequest,
    BrowserArtifactSaved, BrowserArtifactSearchRequest, BrowserArtifactStore, BrowserDocument,
    BrowserDocumentSource, BrowserHeading, BrowserLink, BrowserPreviewRequest,
    BrowserPreviewResult, BrowserRelatedPage, BrowserRuntimeTransport, BrowserScreenshotFormat,
    BrowserScreenshotSaveRequest, BrowserSearchResult, BrowserServiceError, BrowserSidecarClient,
    NativeBrowserArtifactHost, SIDECAR_PROTOCOL_VERSION, find_browser_action,
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    sync::Mutex as AsyncMutex,
};
use uuid::Uuid;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn document(url: &str, title: &str, text: &str) -> BrowserDocument {
    BrowserDocument {
        version: 1,
        source: BrowserDocumentSource {
            url: url.to_owned(),
            final_url: url.to_owned(),
            title: title.to_owned(),
            fetched_at: "2026-11-22T00:00:00.000Z".to_owned(),
            content_type: Some("text/html".to_owned()),
        },
        metadata: Map::new(),
        headings: vec![BrowserHeading {
            level: 1,
            text: title.to_owned(),
            anchor: Some("article".to_owned()),
        }],
        paragraphs: vec![],
        lists: vec![],
        tables: vec![],
        links: vec![BrowserLink {
            text: "next".to_owned(),
            url: "https://example.com/next".to_owned(),
        }],
        images: vec![],
        forms: Some(vec![]),
        text: text.to_owned(),
    }
}

#[tokio::test]
async fn native_artifact_host_persists_searches_previews_and_emits_metadata() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let html = root.join("page with spaces.html");
    fs::write(&html, "<h1>Preview</h1>").unwrap();
    let store = Arc::new(BrowserArtifactStore::new(sandbox.path().join("user-data")));
    let events = Arc::new(Mutex::new(Vec::new()));
    let host = NativeBrowserArtifactHost::new(store, vec![root.clone()], Some(18_080))
        .with_artifact_saved_listener({
            let events = events.clone();
            Arc::new(move |artifact| lock(&events).push(artifact))
        });

    let article = document(
        "https://example.com/article",
        "Native host article",
        "Native host article\nunique-indexable-text",
    );
    let path = host
        .save_artifact(BrowserArtifactSaveRequest {
            project_id: Some("project-1".to_owned()),
            document: article.clone(),
            format: BrowserArtifactFormat::Markdown,
            destination_path: None,
        })
        .await
        .unwrap();
    assert!(PathBuf::from(&path).is_file());
    let next = document(
        "https://example.com/next",
        "Next article",
        "linked destination",
    );
    host.save_artifact(BrowserArtifactSaveRequest {
        project_id: Some("project-1".to_owned()),
        document: next,
        format: BrowserArtifactFormat::Markdown,
        destination_path: None,
    })
    .await
    .unwrap();
    let hits = host
        .search_artifacts(BrowserArtifactSearchRequest {
            project_id: Some("project-1".to_owned()),
            query: "unique-indexable".to_owned(),
            host: Some("example.com".to_owned()),
            crawl_id: Some("ignored-as-in-the-original-store".to_owned()),
            limit: Some(10),
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Native host article");
    let related = host
        .related_artifacts(BrowserArtifactRelatedRequest {
            url: Some(article.source.final_url),
            page_id: None,
            same_host_only: true,
            limit: Some(10),
        })
        .await
        .unwrap();
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].url, "https://example.com/next");
    let markdown_path = root.join("crawl/page.md");
    let json_path = root.join("crawl/page.json");
    host.add_document(BrowserArtifactAddRequest {
        project_id: Some("project-1".to_owned()),
        document: document(
            "https://example.com/crawl",
            "Crawled page",
            "stored under an approved workspace root",
        ),
        paths: Some(BrowserArtifactPathsRequest {
            markdown_path: Some(markdown_path.to_string_lossy().into_owned()),
            json_path: Some(json_path.to_string_lossy().into_owned()),
        }),
        crawl_id: Some("crawl-1".to_owned()),
    })
    .await
    .unwrap();
    assert!(markdown_path.is_file());
    assert!(json_path.is_file());

    let pixels = [0_u8, 1, 2, 3, 4, 5];
    let screenshot = host
        .save_screenshot(BrowserScreenshotSaveRequest {
            data: STANDARD.encode(pixels),
            page_url: "https://example.com/article".to_owned(),
            title: "Shot".to_owned(),
            extension: BrowserScreenshotFormat::Png,
        })
        .await
        .unwrap();
    assert_eq!(fs::read(&screenshot).unwrap(), pixels);
    let preview = host
        .preview_local_file(BrowserPreviewRequest {
            path: html.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
    assert!(
        preview
            .url
            .starts_with("http://127.0.0.1:18080/artifact-preview/")
    );
    assert!(preview.url.ends_with("page%20with%20spaces.html"));

    let saved = BrowserArtifactSaved {
        path: screenshot.clone(),
        page_url: "https://example.com/article".to_owned(),
        title: "Shot".to_owned(),
        saved_at: "2026-11-22T00:00:00.000Z".to_owned(),
    };
    host.artifact_saved(saved.clone()).await.unwrap();
    assert_eq!(lock(&events).len(), 1);
    assert!(!lock(&events)[0].path.is_empty());
    let replay = host.artifact_saved(saved).await.unwrap_err();
    assert_eq!(replay.code, BrowserActionErrorCode::InvalidInput);
    assert_eq!(lock(&events).len(), 1);

    let error = host
        .save_screenshot(BrowserScreenshotSaveRequest {
            data: "not base64".to_owned(),
            page_url: "https://example.com".to_owned(),
            title: "bad".to_owned(),
            extension: BrowserScreenshotFormat::Png,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::InvalidInput);
    let error = host
        .save_screenshot(BrowserScreenshotSaveRequest {
            data: STANDARD.encode(vec![0_u8; BROWSER_SCREENSHOT_MAX_BYTES + 1]),
            page_url: "https://example.com".to_owned(),
            title: "too large".to_owned(),
            extension: BrowserScreenshotFormat::Png,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::PermissionDenied);
}

#[tokio::test]
async fn native_artifact_host_reads_dynamic_preview_authority_per_call() {
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let html = root.join("dynamic.html");
    fs::write(&html, "<h1>Dynamic</h1>").unwrap();
    let roots = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let port = Arc::new(Mutex::new(None));
    let host = NativeBrowserArtifactHost::new(
        Arc::new(BrowserArtifactStore::new(sandbox.path().join("user-data"))),
        Vec::new(),
        None,
    )
    .with_dynamic_environment(
        {
            let roots = Arc::clone(&roots);
            Arc::new(move || lock(&roots).clone())
        },
        {
            let port = Arc::clone(&port);
            Arc::new(move || *lock(&port))
        },
    );
    let request = BrowserPreviewRequest {
        path: html.to_string_lossy().into_owned(),
    };
    assert_eq!(
        host.preview_local_file(request.clone())
            .await
            .unwrap_err()
            .message,
        "Local preview needs Coterm's web server to be running."
    );
    *lock(&port) = Some(18_081);
    assert_eq!(
        host.preview_local_file(request.clone())
            .await
            .unwrap_err()
            .message,
        "No directory is approved for local preview."
    );
    lock(&roots).push(root);
    let preview = host.preview_local_file(request).await.unwrap();
    assert!(
        preview
            .url
            .starts_with("http://127.0.0.1:18081/artifact-preview/")
    );
    assert!(preview.url.ends_with("dynamic.html"));
}

#[derive(Default)]
struct RecordingArtifacts {
    saves: AsyncMutex<Vec<BrowserArtifactSaveRequest>>,
    adds: AsyncMutex<Vec<BrowserArtifactAddRequest>>,
    screenshots: AsyncMutex<Vec<BrowserScreenshotSaveRequest>>,
    searches: AsyncMutex<Vec<BrowserArtifactSearchRequest>>,
    related: AsyncMutex<Vec<BrowserArtifactRelatedRequest>>,
    previews: AsyncMutex<Vec<BrowserPreviewRequest>>,
    events: AsyncMutex<Vec<BrowserArtifactSaved>>,
}

#[async_trait]
impl BrowserArtifactHost for RecordingArtifacts {
    async fn save_artifact(
        &self,
        request: BrowserArtifactSaveRequest,
    ) -> Result<String, BrowserServiceError> {
        self.saves.lock().await.push(request);
        Ok("/native/cache/document.md".to_owned())
    }

    async fn add_document(
        &self,
        request: BrowserArtifactAddRequest,
    ) -> Result<(), BrowserServiceError> {
        self.adds.lock().await.push(request);
        Ok(())
    }

    async fn save_screenshot(
        &self,
        request: BrowserScreenshotSaveRequest,
    ) -> Result<String, BrowserServiceError> {
        self.screenshots.lock().await.push(request);
        Ok("/native/cache/screenshot.png".to_owned())
    }

    async fn search_artifacts(
        &self,
        request: BrowserArtifactSearchRequest,
    ) -> Result<Vec<BrowserSearchResult>, BrowserServiceError> {
        self.searches.lock().await.push(request);
        Ok(vec![])
    }

    async fn related_artifacts(
        &self,
        request: BrowserArtifactRelatedRequest,
    ) -> Result<Vec<BrowserRelatedPage>, BrowserServiceError> {
        self.related.lock().await.push(request);
        Ok(vec![])
    }

    async fn preview_local_file(
        &self,
        request: BrowserPreviewRequest,
    ) -> Result<BrowserPreviewResult, BrowserServiceError> {
        self.previews.lock().await.push(request);
        Ok(BrowserPreviewResult {
            url: "http://127.0.0.1:18080/artifact-preview/token/page.html".to_owned(),
        })
    }

    async fn artifact_saved(
        &self,
        artifact: BrowserArtifactSaved,
    ) -> Result<(), BrowserServiceError> {
        self.events.lock().await.push(artifact);
        Ok(())
    }
}

async fn read(reader: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn send(writer: &mut DuplexStream, message: Value) {
    writer
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
}

fn callback(call_id: &Value, kind: &str, input: Value) -> Value {
    json!({
        "protocol": SIDECAR_PROTOCOL_VERSION,
        "op": "host.callback",
        "id": Uuid::new_v4(),
        "callId": call_id,
        "kind": kind,
        "input": input,
    })
}

fn save_request(text: String) -> BrowserArtifactSaveRequest {
    BrowserArtifactSaveRequest {
        project_id: Some("project-1".to_owned()),
        document: document("https://example.com/large", "Large", &text),
        format: BrowserArtifactFormat::Markdown,
        destination_path: None,
    }
}

#[tokio::test]
async fn document_callbacks_over_one_mebibyte_use_only_the_artifact_transport_budget() {
    let (mut host_input, client_input) = tokio::io::duplex(65_536);
    let (client_output, host_output) = tokio::io::duplex(65_536);
    let artifacts = Arc::new(RecordingArtifacts::default());
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        let large = save_request("界".repeat(400_000));
        assert!(serde_json::to_vec(&large).unwrap().len() > 1_000_000);
        let save = callback(
            &execute["id"],
            "artifactSave",
            serde_json::to_value(large).unwrap(),
        );
        send(&mut host_input, save.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], save["id"]);
        assert_eq!(response["ok"], true);
        assert_eq!(response["result"], "/native/cache/document.md");
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": {"artifactPath": "cached"}}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new_with_artifact_host(
        client_output,
        client_input,
        artifacts.clone(),
    );
    client
        .execute(
            find_browser_action("extract", BrowserActionTransport::Http).unwrap(),
            json!({"pageId": "page-1", "format": "markdown"}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert_eq!(artifacts.saves.lock().await.len(), 1);
    assert_eq!(
        artifacts.saves.lock().await[0]
            .document
            .text
            .encode_utf16()
            .count(),
        400_000
    );
}

#[tokio::test]
async fn screenshot_bytes_and_metadata_stay_in_their_own_callbacks() {
    let (mut host_input, client_input) = tokio::io::duplex(65_536);
    let (client_output, host_output) = tokio::io::duplex(65_536);
    let artifacts = Arc::new(RecordingArtifacts::default());
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        let data = STANDARD.encode(vec![7_u8; 1_100_000]);
        let screenshot = callback(
            &execute["id"],
            "artifactScreenshot",
            json!({
                "data": data,
                "pageUrl": "https://example.com",
                "title": "Shot",
                "extension": "png",
            }),
        );
        assert!(serde_json::to_vec(&screenshot).unwrap().len() > 1_000_000);
        send(&mut host_input, screenshot.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], screenshot["id"]);
        assert_eq!(response["result"], "/native/cache/screenshot.png");

        let event = callback(
            &execute["id"],
            "artifactSaved",
            json!({
                "path": "/native/cache/screenshot.png",
                "pageUrl": "https://example.com",
                "title": "Shot",
                "savedAt": "2026-11-22T00:00:00.000Z",
            }),
        );
        send(&mut host_input, event.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], event["id"]);
        assert_eq!(response["ok"], true);
        assert_eq!(response["result"], Value::Null);
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": {"artifactPath": "cached"}}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new_with_artifact_host(
        client_output,
        client_input,
        artifacts.clone(),
    );
    client
        .execute(
            find_browser_action("screenshot", BrowserActionTransport::Http).unwrap(),
            json!({"pageId": "page-1", "artifactOnly": false}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert_eq!(artifacts.screenshots.lock().await.len(), 1);
    assert_eq!(artifacts.events.lock().await.len(), 1);
}

#[tokio::test]
async fn artifact_budget_does_not_relax_the_ordinary_response_limit() {
    let (mut host_input, client_input) = tokio::io::duplex(65_536);
    let (client_output, host_output) = tokio::io::duplex(65_536);
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": "x".repeat(1_000_100)}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new(client_output, client_input);
    let error = client
        .execute(
            find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
            json!({}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::InternalError);
    script.await.unwrap();
}

#[tokio::test]
async fn artifact_callbacks_reject_wrong_actions_paths_and_artifact_only_events() {
    let (mut host_input, client_input) = tokio::io::duplex(65_536);
    let (client_output, host_output) = tokio::io::duplex(65_536);
    let artifacts = Arc::new(RecordingArtifacts::default());
    let script = tokio::spawn(async move {
        let mut reader = BufReader::new(host_output);
        let execute = read(&mut reader).await;
        let preview = callback(
            &execute["id"],
            "previewLocalFile",
            json!({"path": "/different.html"}),
        );
        send(&mut host_input, preview.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], preview["id"]);
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["code"], "invalid_input");
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": null}),
        )
        .await;

        let execute = read(&mut reader).await;
        let event = callback(
            &execute["id"],
            "artifactSaved",
            json!({
                "path": "/native/cache/screenshot.png",
                "pageUrl": "https://example.com",
                "title": "Shot",
                "savedAt": "2026-11-22T00:00:00.000Z",
            }),
        );
        send(&mut host_input, event.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], event["id"]);
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["code"], "invalid_input");
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": null}),
        )
        .await;

        let execute = read(&mut reader).await;
        let save = callback(
            &execute["id"],
            "artifactSave",
            serde_json::to_value(save_request("not allowed".to_owned())).unwrap(),
        );
        send(&mut host_input, save.clone()).await;
        let response = read(&mut reader).await;
        assert_eq!(response["id"], save["id"]);
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["code"], "invalid_input");
        send(
            &mut host_input,
            json!({"id": execute["id"], "ok": true, "result": []}),
        )
        .await;
    });
    let client = BrowserSidecarClient::new_with_artifact_host(
        client_output,
        client_input,
        artifacts.clone(),
    );
    client
        .execute(
            find_browser_action("previewLocalFile", BrowserActionTransport::Http).unwrap(),
            json!({"path": "/approved.html"}),
        )
        .await
        .unwrap();
    client
        .execute(
            find_browser_action("screenshot", BrowserActionTransport::Http).unwrap(),
            json!({"pageId": "page-1", "artifactOnly": true}),
        )
        .await
        .unwrap();
    client
        .execute(
            find_browser_action("listSessions", BrowserActionTransport::Http).unwrap(),
            json!({}),
        )
        .await
        .unwrap();
    script.await.unwrap();
    assert!(artifacts.previews.lock().await.is_empty());
    assert!(artifacts.events.lock().await.is_empty());
    assert!(artifacts.saves.lock().await.is_empty());
}
