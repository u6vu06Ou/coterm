use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use coterm_browser::{
    BrowserActionErrorCode, BrowserArtifactFormat, BrowserArtifactPaths, BrowserArtifactSaveInput,
    BrowserArtifactSearchInput, BrowserArtifactStore, BrowserDocument, BrowserDocumentSource,
    BrowserHeading, BrowserLink, BrowserRelatedQuery, BrowserScreenshotFormat,
};
use serde_json::Map;

fn document(url: &str, title: &str, text: &str) -> BrowserDocument {
    BrowserDocument {
        version: 1,
        source: BrowserDocumentSource {
            url: url.to_owned(),
            final_url: url.to_owned(),
            title: title.to_owned(),
            fetched_at: "2026-07-24T00:00:00.000Z".to_owned(),
            content_type: Some("text/html".to_owned()),
        },
        metadata: Map::new(),
        headings: vec![BrowserHeading {
            level: 1,
            text: "Example Article".to_owned(),
            anchor: Some("article".to_owned()),
        }],
        paragraphs: vec![],
        lists: vec![],
        tables: vec![],
        links: vec![],
        images: vec![],
        forms: Some(vec![]),
        text: text.to_owned(),
    }
}

fn save_input<'a>(document: &'a BrowserDocument) -> BrowserArtifactSaveInput<'a> {
    BrowserArtifactSaveInput {
        project_id: Some("project-1"),
        document,
        format: BrowserArtifactFormat::Markdown,
        destination_path: None,
    }
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).expect("artifact must be readable")
}

#[tokio::test]
async fn browser_artifacts_writes_json_markdown_and_searches_chunks() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    let document = document(
        "https://example.com/article",
        "Example Article",
        "Example Article\nA searchable browser document.",
    );
    let markdown = store.save(save_input(&document)).await.unwrap();
    assert_eq!(markdown.extension().unwrap(), "md");
    assert!(text(&markdown).contains("# Example Article"));
    let json_path = store
        .save(BrowserArtifactSaveInput {
            format: BrowserArtifactFormat::Json,
            ..save_input(&document)
        })
        .await
        .unwrap();
    assert!(json_path.exists());
    let indexed_markdown = json_path.with_extension("md");
    let json: serde_json::Value = serde_json::from_str(&text(&json_path)).unwrap();
    assert_eq!(json["source"]["finalUrl"], document.source.final_url);

    let hits = store.search(BrowserArtifactSearchInput {
        project_id: Some("project-1"),
        query: "searchable",
        host: None,
        limit: None,
    });
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Example Article");
    assert_eq!(hits[0].chunk_id, "article");
    assert_eq!(hits[0].source_file, indexed_markdown.to_string_lossy());
    assert!(hits[0].snippet.contains("searchable"));
    assert!(hits[0].score > 0.0);
    assert_eq!(
        store
            .read(indexed_markdown.to_str().unwrap())
            .await
            .unwrap(),
        text(&indexed_markdown)
    );

    assert!(
        store
            .search(BrowserArtifactSearchInput {
                project_id: None,
                query: "x",
                host: None,
                limit: None
            })
            .is_empty()
    );
    assert!(
        store
            .search(BrowserArtifactSearchInput {
                project_id: Some("other"),
                query: "searchable",
                host: None,
                limit: None
            })
            .is_empty()
    );
    store.close();
    store.close();
}

#[tokio::test]
async fn browser_artifacts_deduplicates_without_rewriting_and_supports_text_format() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    let original = document("https://example.com/a", "Original", "same body");
    let first = store.save(save_input(&original)).await.unwrap();
    fs::write(&first, "sentinel proving no rewrite").unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let updated = document("https://example.com/a", "Updated", "same body");
    let second = store
        .save(BrowserArtifactSaveInput {
            format: BrowserArtifactFormat::Text,
            project_id: Some("project-2"),
            ..save_input(&updated)
        })
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(text(&first), "sentinel proving no rewrite");
    let hits = store.search(BrowserArtifactSearchInput {
        project_id: None,
        query: "same",
        host: None,
        limit: None,
    });
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].title, "Updated",
        "dedupe refreshes metadata without rewriting content"
    );
    assert!(
        store
            .search(BrowserArtifactSearchInput {
                project_id: Some("project-1"),
                query: "same",
                host: None,
                limit: None,
            })
            .is_empty()
    );
    assert_eq!(
        store
            .search(BrowserArtifactSearchInput {
                project_id: Some("project-2"),
                query: "same",
                host: None,
                limit: None,
            })
            .len(),
        1
    );
}

#[tokio::test]
async fn browser_artifacts_rejects_relative_outside_and_symlink_paths() {
    let sandbox = tempfile::tempdir().unwrap();
    let user_data = sandbox.path().join("user-data");
    fs::create_dir_all(&user_data).unwrap();
    let store = BrowserArtifactStore::new(&user_data);
    let document = document("https://example.com/a", "A", "body");
    let relative = store
        .save(BrowserArtifactSaveInput {
            destination_path: Some("relative"),
            ..save_input(&document)
        })
        .await
        .unwrap_err();
    assert_eq!(relative.code, BrowserActionErrorCode::PolicyDenied);
    let outside = sandbox.path().join("outside");
    let error = store
        .save(BrowserArtifactSaveInput {
            destination_path: Some(outside.to_str().unwrap()),
            ..save_input(&document)
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);
    assert!(error.message.contains("outside"));
    let saved = store.save(save_input(&document)).await.unwrap();

    let linked = sandbox.path().with_extension("artifact-link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(sandbox.path(), &linked).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(sandbox.path(), &linked).is_err() {
        // Creating a directory symlink needs Developer Mode or an elevated
        // privilege on Windows. The surrounding path-policy checks still run.
        assert!(!linked.exists());
    }
    if linked.exists() {
        let error = store
            .save(BrowserArtifactSaveInput {
                destination_path: Some(linked.join("nested").to_str().unwrap()),
                ..save_input(&document)
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);
    }
    assert_eq!(
        store.read(saved.to_str().unwrap()).await.unwrap(),
        text(&saved)
    );
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("x.md"), "outside").unwrap();
    let outside_read = store
        .read(outside.join("x.md").to_str().unwrap())
        .await
        .unwrap_err();
    assert_eq!(outside_read.code, BrowserActionErrorCode::PolicyDenied);
}

#[tokio::test]
async fn browser_artifacts_saves_bounded_screenshot_records() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = Arc::new(BrowserArtifactStore::new(sandbox.path()));
    let path = store
        .save_screenshot(
            &[0, 1, 2, 255],
            "about:blank",
            "../Screenshot",
            BrowserScreenshotFormat::Png,
        )
        .await
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0, 1, 2, 255]);
    assert_eq!(path.extension().unwrap(), "png");
    assert!(path.starts_with(sandbox.path().join("browser-cache").join("page")));
    assert_eq!(
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .matches('.')
            .count(),
        1
    );
    let jpeg = store
        .save_screenshot(
            &[1],
            "https://example.com/a",
            "Picture",
            BrowserScreenshotFormat::Jpeg,
        )
        .await
        .unwrap();
    assert_eq!(jpeg.extension().unwrap(), "jpeg");
}

#[tokio::test]
async fn browser_artifacts_related_pages_and_unicode_chunks_match_contract() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    let mut first = document("https://example.com/a", "First", &"界".repeat(2_401));
    first.links = vec![
        BrowserLink {
            text: "B".to_owned(),
            url: "/b".to_owned(),
        },
        BrowserLink {
            text: "B again".to_owned(),
            url: "https://example.com/b".to_owned(),
        },
        BrowserLink {
            text: "self".to_owned(),
            url: "/a".to_owned(),
        },
        BrowserLink {
            text: "bad".to_owned(),
            url: "://bad".to_owned(),
        },
    ];
    let mut second = document("https://example.com/b", "Second", "link back");
    second.links = vec![BrowserLink {
        text: "A".to_owned(),
        url: "/a".to_owned(),
    }];
    store.save(save_input(&first)).await.unwrap();
    store.save(save_input(&second)).await.unwrap();
    let mut incoming_only = document("https://example.com/c", "Incoming", "incoming only");
    incoming_only.links = vec![BrowserLink {
        text: "B".to_owned(),
        url: "/b".to_owned(),
    }];
    store.save(save_input(&incoming_only)).await.unwrap();

    let related = store.related(BrowserRelatedQuery {
        url: Some("https://example.com/a"),
        page_id: None,
        same_host_only: true,
        limit: None,
    });
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].url, "https://example.com/b");
    assert_eq!(related[0].direction, "out");
    let inbound = store.related(BrowserRelatedQuery {
        url: Some("https://example.com/b"),
        page_id: None,
        same_host_only: false,
        limit: None,
    });
    assert_eq!(inbound.len(), 2);
    assert_eq!(inbound[0].url, "https://example.com/a");
    assert_eq!(inbound[0].direction, "out");
    assert_eq!(inbound[1].url, "https://example.com/c");
    assert_eq!(inbound[1].direction, "in");
    let missing = store.related(BrowserRelatedQuery {
        url: None,
        page_id: None,
        same_host_only: false,
        limit: None,
    });
    assert!(missing.is_empty());

    let unicode_hits = store.search(BrowserArtifactSearchInput {
        project_id: None,
        query: "界界",
        host: Some("example.com"),
        limit: Some(1),
    });
    assert!(!unicode_hits.is_empty());
    assert!(!unicode_hits[0].snippet.is_empty());
}

#[tokio::test]
async fn browser_artifacts_refreshes_links_when_text_is_unchanged() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    let target = document("https://example.com/b", "Target", "target");
    store.save(save_input(&target)).await.unwrap();
    let mut page = document("https://example.com/a", "Page", "unchanged text");
    store.save(save_input(&page)).await.unwrap();
    assert!(
        store
            .related(BrowserRelatedQuery {
                url: Some("https://example.com/a"),
                ..Default::default()
            })
            .is_empty()
    );

    page.links = vec![BrowserLink {
        text: "target".to_owned(),
        url: "/b".to_owned(),
    }];
    store.save(save_input(&page)).await.unwrap();
    let related = store.related(BrowserRelatedQuery {
        url: Some("https://example.com/a"),
        ..Default::default()
    });
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].url, target.source.final_url);
}

#[tokio::test]
async fn browser_artifacts_indexes_preheading_text_and_case_insensitive_snippets() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    let introductory = document(
        "https://example.com/intro",
        "Intro",
        "preface-token\nExample Article\nbody",
    );
    store.save(save_input(&introductory)).await.unwrap();
    let hits = store.search(BrowserArtifactSearchInput {
        project_id: Some(""),
        query: "preface",
        host: Some(""),
        limit: None,
    });
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].chunk_id, "top");

    let case_document = document(
        "https://example.com/case",
        "Case",
        &format!("{}ab needle\nExample Article", "x".repeat(90)),
    );
    store.save(save_input(&case_document)).await.unwrap();
    let hits = store.search(BrowserArtifactSearchInput {
        project_id: None,
        query: "AB",
        host: None,
        limit: None,
    });
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("ab needle"));
}

#[tokio::test]
async fn browser_artifacts_add_document_honors_explicit_paths() {
    let sandbox = tempfile::tempdir().unwrap();
    let user_data = sandbox.path().join("user-data");
    std::fs::create_dir_all(&user_data).unwrap();
    let store = BrowserArtifactStore::new(&user_data);
    let document = document("https://example.com/added", "Added", "added content");
    let directory = sandbox.path().join("workspace").join("crawl");
    std::fs::create_dir_all(&directory).unwrap();
    let markdown = directory.join("1.md");
    let json = directory.join("1.json");
    let denied = store
        .add_document(
            Some("project-2"),
            &document,
            Some(BrowserArtifactPaths {
                markdown_path: Some(&markdown),
                json_path: Some(&json),
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(denied.code, BrowserActionErrorCode::PolicyDenied);
    assert!(!markdown.exists());

    store
        .add_document_with_roots(
            Some("project-2"),
            &document,
            Some(BrowserArtifactPaths {
                markdown_path: Some(&markdown),
                json_path: Some(&json),
            }),
            std::slice::from_ref(&directory),
        )
        .await
        .unwrap();
    assert!(text(&markdown).contains("# Added"));
    assert!(json.exists());
    assert_eq!(
        store.search(BrowserArtifactSearchInput {
            project_id: Some("project-2"),
            query: "added",
            host: None,
            limit: None,
        })[0]
            .source_file,
        markdown.to_string_lossy()
    );
}

#[tokio::test]
async fn browser_artifacts_preview_is_scoped_html_and_url_encodes_names() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    let site = sandbox.path().join("site");
    fs::create_dir_all(&site).unwrap();
    let html = site.join(if cfg!(windows) {
        "scene #.HTML"
    } else {
        "scene #?.HTML"
    });
    fs::write(&html, "<html></html>").unwrap();
    fs::write(site.join("secret.txt"), "nope").unwrap();
    assert_eq!(
        store
            .preview_local_file(html.to_str().unwrap(), None, std::slice::from_ref(&site))
            .await
            .unwrap_err()
            .message,
        "Local preview needs Coterm's web server to be running."
    );
    assert_eq!(
        store
            .preview_local_file(html.to_str().unwrap(), Some(18432), &[])
            .await
            .unwrap_err()
            .message,
        "No directory is approved for local preview."
    );
    let url = store
        .preview_local_file(
            html.to_str().unwrap(),
            Some(18432),
            std::slice::from_ref(&site),
        )
        .await
        .unwrap();
    assert!(url.starts_with("http://127.0.0.1:18432/artifact-preview/"));
    let expected_suffix = if cfg!(windows) {
        "/scene%20%23.HTML"
    } else {
        "/scene%20%23%3F.HTML"
    };
    assert!(url.ends_with(expected_suffix), "{url}");
    for forbidden in [site.join("secret.txt"), sandbox.path().join("missing.html")] {
        assert!(
            store
                .preview_local_file(
                    forbidden.to_str().unwrap(),
                    Some(18432),
                    std::slice::from_ref(&site)
                )
                .await
                .is_err()
        );
    }
    let symlink_root = sandbox.path().join("linked-site");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&site, &symlink_root).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(&site, &symlink_root).is_err() {
        assert!(!symlink_root.exists());
    }
    if symlink_root.exists() {
        let via_root = symlink_root.join(html.file_name().unwrap());
        assert!(
            store
                .preview_local_file(
                    via_root.to_str().unwrap(),
                    Some(18432),
                    std::slice::from_ref(&site)
                )
                .await
                .is_ok()
        );
        let error = store
            .preview_local_file(
                html.to_str().unwrap(),
                Some(18432),
                std::slice::from_ref(&symlink_root),
            )
            .await;
        assert!(error.is_ok());
    }
}

#[test]
fn browser_artifacts_recovers_malformed_and_old_sidecar_databases() {
    let sandbox = tempfile::tempdir().unwrap();
    let path = sandbox.path().join("browser-index.sqlite");
    fs::write(&path, b"not sqlite").unwrap();
    let store = BrowserArtifactStore::new(sandbox.path());
    assert!(
        store
            .search(BrowserArtifactSearchInput {
                project_id: None,
                query: "anything",
                host: None,
                limit: None,
            })
            .is_empty()
    );
    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
    drop(connection);
    store.close();

    // Recreate an old-version sidecar directly; opening search resets it rather
    // than trying to mix incompatible chunks into the current schema.
    let store = BrowserArtifactStore::new(sandbox.path());
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA user_version = 0;")
        .unwrap();
    drop(connection);
    assert!(
        store
            .search(BrowserArtifactSearchInput {
                project_id: None,
                query: "anything",
                host: None,
                limit: None,
            })
            .is_empty()
    );
    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
}

#[tokio::test]
async fn browser_artifacts_handles_many_concurrent_deduped_saves() {
    let sandbox = tempfile::tempdir().unwrap();
    let store = Arc::new(BrowserArtifactStore::new(sandbox.path()));
    let document = Arc::new(document(
        "https://example.com/shared",
        "Shared",
        "same content",
    ));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = Arc::clone(&store);
        let document = Arc::clone(&document);
        tasks.push(tokio::spawn(async move {
            store.save(save_input(&document)).await.unwrap()
        }));
    }
    let mut paths = Vec::new();
    for task in tasks {
        paths.push(task.await.unwrap());
    }
    assert!(paths.windows(2).all(|pair| pair[0] == pair[1]));
    assert!(paths[0].exists());
}

#[allow(dead_code)]
fn _assert_public_types_are_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BrowserArtifactStore>();
    let _ = PathBuf::new();
}
