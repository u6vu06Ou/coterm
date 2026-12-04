//! Connect the fixed desktop command surface to SQLite-backed workspace operations.

use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};

use coterm_contracts::ErrorEnvelope;
use coterm_core::{
    CheckpointManager, WorkspaceError, WorkspaceFiles, WorkspaceOperations, WorkspaceResult,
    WorktreeManager,
};
use serde_json::Value;

use crate::CommandRouter;

#[cfg(test)]
pub fn register_workspace_commands(
    router: &CommandRouter,
    operations: &WorkspaceOperations,
) -> Result<(), ErrorEnvelope> {
    let launch_provider = Arc::new(crate::provider_commands::NativeAgentLaunchProvider::new(
        operations,
    ));
    register_workspace_commands_with_web_port(
        router,
        operations,
        Arc::new(AtomicU16::new(0)),
        launch_provider,
    )
}

pub fn register_workspace_commands_with_web_port(
    router: &CommandRouter,
    operations: &WorkspaceOperations,
    web_port: Arc<AtomicU16>,
    launch_provider: Arc<crate::provider_commands::NativeAgentLaunchProvider>,
) -> Result<(), ErrorEnvelope> {
    macro_rules! register_file_command {
        ($command:literal, $method:ident) => {{
            let command_web_port = Arc::clone(&web_port);
            let files = WorkspaceFiles::new(operations).with_web_port(move || {
                let port = command_web_port.load(Ordering::Acquire);
                (port != 0).then_some(port)
            });
            router.register($command, move |input| {
                let files = files.clone();
                async move {
                    files
                        .$method(field(input, "input"))
                        .await
                        .map_err(Into::into)
                }
            })?;
        }};
    }

    macro_rules! register_workspace_async {
        ($command:literal, $method:ident) => {{
            let command_operations = operations.clone();
            router.register($command, move |input| {
                let operations = command_operations.clone();
                async move {
                    operations
                        .$method(field(input, "input"))
                        .await
                        .map_err(Into::into)
                }
            })?;
        }};
    }

    register_sync(router, operations, "app:bootstrap", |operations, _| {
        operations.bootstrap()
    })?;
    register_sync(router, operations, "settings:get", |operations, _| {
        operations.get_settings()
    })?;
    register_sync(router, operations, "dock:get-layout", |operations, _| {
        operations.get_dock_layout()
    })?;
    register_sync(router, operations, "settings:set", |operations, input| {
        operations.set_settings(field(input, "settings"))
    })?;
    register_sync(
        router,
        operations,
        "session-index:status",
        |operations, _| operations.session_index_status(),
    )?;
    register_sync(router, operations, "search:global", |operations, input| {
        operations.search(field(input, "input"))
    })?;
    register_file_command!("workspace:list", list_workspace);
    register_file_command!("workspace:search", search_workspace);
    register_file_command!("workspace:rename", rename_workspace);
    register_file_command!("workspace:create-file", create_workspace_file);
    register_file_command!("workspace:create-directory", create_workspace_directory);
    register_file_command!("workspace:delete", delete_workspace);
    register_file_command!("workspace:duplicate", duplicate_workspace);
    register_file_command!("workspace:reveal", reveal_workspace);
    register_file_command!("workspace:open-external", open_workspace_external);
    register_file_command!("artifact:read", read_artifact);
    register_file_command!("artifact:workbook-read", read_artifact_workbook);
    register_file_command!("artifact:presentation-read", read_artifact_presentation);
    register_file_command!("artifact:write", write_artifact);
    register_file_command!("artifact:reveal", reveal_artifact);
    register_file_command!("artifact:open-external", open_artifact_external);

    register_sync(router, operations, "worktree:list", |operations, input| {
        operations.list_worktrees(field(input, "input"))
    })?;
    register_sync(router, operations, "worktree:get", |operations, input| {
        operations.get_worktree(field(input, "input"))
    })?;
    let worktrees = WorktreeManager::new(operations);
    router.register("worktree:create", {
        let worktrees = worktrees.clone();
        move |input| {
            let worktrees = worktrees.clone();
            async move {
                worktrees
                    .create(field(input, "input"))
                    .await
                    .map_err(Into::into)
            }
        }
    })?;
    router.register("worktree:bind-session", {
        let worktrees = worktrees.clone();
        move |input| {
            let worktrees = worktrees.clone();
            async move {
                worktrees
                    .bind_session(field(input, "input"))
                    .await
                    .map_err(Into::into)
            }
        }
    })?;
    router.register("worktree:resume", {
        let worktrees = worktrees.clone();
        let launch_provider = Arc::clone(&launch_provider);
        move |input| {
            let worktrees = worktrees.clone();
            let launch_provider = Arc::clone(&launch_provider);
            async move {
                worktrees
                    .resume(field(input, "input"), launch_provider.as_ref())
                    .await
                    .map_err(Into::into)
            }
        }
    })?;
    router.register("worktree:diff-summary", {
        let worktrees = worktrees.clone();
        move |input| {
            let worktrees = worktrees.clone();
            async move {
                worktrees
                    .diff_summary(field(input, "input"))
                    .await
                    .map_err(Into::into)
            }
        }
    })?;
    router.register("worktree:merge", {
        let worktrees = worktrees.clone();
        move |input| {
            let worktrees = worktrees.clone();
            async move {
                worktrees
                    .merge(field(input, "input"))
                    .await
                    .map_err(Into::into)
            }
        }
    })?;
    router.register("worktree:abort", {
        let worktrees = worktrees.clone();
        move |input| {
            let worktrees = worktrees.clone();
            async move {
                worktrees
                    .abort(field(input, "input"))
                    .await
                    .map_err(Into::into)
            }
        }
    })?;
    router.register("worktree:cleanup", move |input| {
        let worktrees = worktrees.clone();
        async move {
            worktrees
                .cleanup(field(input, "input"))
                .await
                .map_err(Into::into)
        }
    })?;
    register_sync(
        router,
        operations,
        "checkpoint:list",
        |operations, input| operations.list_checkpoints(field(input, "input")),
    )?;
    register_sync(router, operations, "checkpoint:get", |operations, input| {
        operations.get_checkpoint(field(input, "input"))
    })?;
    let checkpoints = CheckpointManager::new(operations);
    macro_rules! register_checkpoint_command {
        ($command:literal, $method:ident) => {{
            let checkpoints = checkpoints.clone();
            router.register($command, move |input| {
                let checkpoints = checkpoints.clone();
                async move {
                    checkpoints
                        .$method(field(input, "input"))
                        .await
                        .map_err(Into::into)
                }
            })?;
        }};
    }
    register_checkpoint_command!("checkpoint:diff", diff);
    register_checkpoint_command!("checkpoint:restore-preview", restore_preview);
    register_checkpoint_command!("checkpoint:restore", restore);
    register_checkpoint_command!("checkpoint:restore-hunk", restore_hunk);
    register_checkpoint_command!("checkpoint:undo", undo);
    register_checkpoint_command!("checkpoint:redo", redo);
    register_checkpoint_command!("checkpoint:create-explicit", create_explicit);

    register_sync(
        router,
        operations,
        "projects:rename",
        |operations, input| operations.rename_project(field(input, "input")),
    )?;
    register_sync(router, operations, "projects:pin", |operations, input| {
        operations.pin_project(field(input, "input"))
    })?;
    register_sync(
        router,
        operations,
        "projects:reorder",
        |operations, input| operations.reorder_projects(field(input, "input")),
    )?;
    register_sync(
        router,
        operations,
        "projects:archive",
        |operations, input| operations.archive_project(field(input, "input")),
    )?;
    let delete_project_operations = operations.clone();
    router.register("project:delete", move |input| {
        let operations = delete_project_operations.clone();
        async move {
            operations
                .delete_project(field(input, "input"))
                .await
                .map_err(Into::into)
        }
    })?;

    register_sync(
        router,
        operations,
        "conversations:create",
        |operations, input| operations.create_conversation(field(input, "input")),
    )?;
    register_sync(
        router,
        operations,
        "conversations:continue",
        |operations, input| operations.continue_conversation(field(input, "input")),
    )?;
    register_sync(
        router,
        operations,
        "conversations:rename",
        |operations, input| operations.rename_conversation(field(input, "input")),
    )?;
    register_sync(
        router,
        operations,
        "conversations:archive",
        |operations, input| operations.archive_conversation(field(input, "input")),
    )?;
    register_sync(
        router,
        operations,
        "conversations:events",
        |operations, input| operations.list_events(&string_field(input, "conversationId")?),
    )?;
    register_sync(
        router,
        operations,
        "conversations:model",
        |operations, input| operations.set_conversation_model(field(input, "input")),
    )?;
    register_sync(
        router,
        operations,
        "conversations:session",
        |operations, input| operations.provider_session(&string_field(input, "conversationId")?),
    )?;
    register_sync(
        router,
        operations,
        "projects:sessions",
        |operations, input| operations.project_sessions(&string_field(input, "projectId")?),
    )?;

    register_workspace_async!("conversations:summarize", summarize_conversation);
    register_workspace_async!("claude-history:list", list_claude_history);
    register_workspace_async!("claude-history:read", read_claude_history);
    register_workspace_async!("claude-history:adopt", adopt_claude_history);
    register_workspace_async!("upload:save", save_upload);

    let create_operations = operations.clone();
    router.register("projects:create", move |input| {
        let operations = create_operations.clone();
        async move {
            operations
                .create_project(field(input, "input"))
                .await
                .map_err(Into::into)
        }
    })?;
    let delete_operations = operations.clone();
    router.register("conversations:delete", move |input| {
        let operations = delete_operations.clone();
        async move {
            let result: WorkspaceResult<Value> = async {
                let conversation_id = string_field(input, "conversationId")?;
                operations.delete_conversation(&conversation_id).await
            }
            .await;
            result.map_err(Into::into)
        }
    })?;
    Ok(())
}

fn register_sync<F>(
    router: &CommandRouter,
    operations: &WorkspaceOperations,
    command: &'static str,
    handler: F,
) -> Result<(), ErrorEnvelope>
where
    F: Fn(&WorkspaceOperations, Value) -> WorkspaceResult<Value> + Send + Sync + 'static,
{
    let operations = operations.clone();
    router.register(command, move |input| {
        let result = handler(&operations, input);
        // The operation is synchronous and releases its repository lock before
        // this future is returned, so the mutex is never held across an await.
        std::future::ready(result.map_err(Into::into))
    })
}

fn field(input: Value, name: &str) -> Value {
    input.get(name).cloned().unwrap_or(Value::Null)
}

fn string_field(input: Value, name: &str) -> WorkspaceResult<String> {
    input
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(WorkspaceError::InvalidInput("Invalid workspace ID."))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use coterm_contracts::dto::{
        CheckpointKind, CheckpointPhase, CheckpointStatus, CreateProjectInput,
        WorktreePermissionsPreset,
    };
    use coterm_core::{
        AppEventBus, ClaudeHistory, ConversationSummarizer, ProviderAdapter, ProviderResult,
        ProviderRunContext, ProviderRunResult, WorkspaceOperations,
    };
    use coterm_storage::{CreateCheckpointRecord, CreateWorktreeRecord, Repository};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::register_workspace_commands;
    use crate::CommandRouter;

    struct SummaryAdapter;

    #[async_trait]
    impl ProviderAdapter for SummaryAdapter {
        fn profiles(&self) -> Vec<String> {
            vec![
                "claude-local-main".to_owned(),
                "claude-local-long".to_owned(),
            ]
        }

        async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult> {
            Ok(ProviderRunResult {
                native_session_id: None,
                final_text: if context.prompt.contains("FINAL_JSON") {
                    json!({
                        "name": "Native command summary",
                        "brief": "Brief",
                        "longTermGoal": "Goal",
                        "recentSummary": "Recent"
                    })
                    .to_string()
                } else {
                    "fragment".to_owned()
                },
                token_usage: None,
            })
        }
    }

    #[tokio::test]
    async fn workspace_commands_summary_history_and_adoption_use_native_services() {
        let root = TempDir::new().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        let repository = operations.repository_handle();
        let project = repository
            .lock()
            .unwrap()
            .create_project(CreateProjectInput {
                name: "History commands".to_owned(),
                workspace_path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        operations
            .set_conversation_summarizer(std::sync::Arc::new(ConversationSummarizer::new(
                repository.clone(),
                vec![std::sync::Arc::new(SummaryAdapter)],
            )))
            .unwrap();
        let history = root.path().join("claude-projects");
        let session_directory = history.join("native");
        std::fs::create_dir_all(&session_directory).unwrap();
        std::fs::write(
            session_directory.join("native-session.jsonl"),
            json!({
                "cwd": workspace,
                "timestamp": "2026-06-21T10:00:00.000Z",
                "message": {"role": "user", "model": "claude-sonnet-5", "content": "Native title"}
            })
            .to_string(),
        )
        .unwrap();
        operations
            .set_claude_history(std::sync::Arc::new(ClaudeHistory::new(history)))
            .unwrap();
        let router = CommandRouter::default();
        register_workspace_commands(&router, &operations).unwrap();

        let conversation = repository
            .lock()
            .unwrap()
            .create_conversation(coterm_contracts::dto::CreateConversationInput {
                project_id: project.id.clone(),
                name: "Original".to_owned(),
                provider: "claude-local-main".to_owned(),
            })
            .unwrap();
        {
            let mut repository = repository.lock().unwrap();
            let turn_id = repository.start_turn(&conversation.id, None, None).unwrap();
            repository
                .append_event(coterm_storage::AppendEventInput {
                    conversation_id: conversation.id.clone(),
                    turn_id: turn_id.clone(),
                    provider_session_id: None,
                    turn_group_id: None,
                    event_type: coterm_contracts::dto::EventType::UserMessage,
                    summary: "user message".to_owned(),
                    payload: serde_json::Map::from_iter([(
                        "text".to_owned(),
                        json!("Summarize me"),
                    )]),
                })
                .unwrap();
            repository
                .complete_turn(&turn_id, coterm_storage::TurnCompletionStatus::Completed)
                .unwrap();
        }

        let summarized = router
            .invoke(
                "conversations:summarize",
                json!({"input":{"conversationId":conversation.id}}),
            )
            .await
            .unwrap();
        assert_eq!(summarized["name"], "Native command summary");
        assert_eq!(summarized["summary"]["brief"], "Brief");
        assert_eq!(summarized["summary"]["partial"], false);
        assert_eq!(
            repository
                .lock()
                .unwrap()
                .get_conversation(&conversation.id)
                .unwrap()
                .unwrap()
                .name,
            "Native command summary"
        );

        let listed = router
            .invoke(
                "claude-history:list",
                json!({"input":{"projectId":project.id}}),
            )
            .await
            .unwrap();
        assert_eq!(listed[0]["nativeSessionId"], "native-session");
        let key = listed[0]["key"].as_str().unwrap().to_owned();
        let transcript = router
            .invoke(
                "claude-history:read",
                json!({"input":{"projectId":project.id,"key":key}}),
            )
            .await
            .unwrap();
        assert_eq!(transcript["messages"][0]["text"], "Native title");
        assert!(transcript.get("file").is_none());

        let adopted = router
            .invoke(
                "claude-history:adopt",
                json!({"input":{"projectId":project.id,"key":key}}),
            )
            .await
            .unwrap();
        assert_eq!(adopted["name"], "Native title");
        let reused = router
            .invoke(
                "claude-history:adopt",
                json!({"input":{"projectId":project.id,"key":key}}),
            )
            .await
            .unwrap();
        assert_eq!(adopted["id"], reused["id"]);
        let provider_session = repository
            .lock()
            .unwrap()
            .get_or_create_provider_session(adopted["id"].as_str().unwrap(), "claude-official")
            .unwrap();
        assert_eq!(
            provider_session.native_session_id.as_deref(),
            Some("native-session")
        );
        let invalid = router
            .invoke(
                "claude-history:read",
                json!({"input":{"projectId":project.id,"key":"bad"}}),
            )
            .await
            .unwrap_err();
        assert_eq!(invalid.error.code, "CLAUDE_HISTORY_FAILED");
    }

    #[tokio::test]
    async fn workspace_commands_dispatch_to_real_storage_without_mock_handlers() {
        let root = TempDir::new().expect("tempdir");
        let workspace = root.path().join("workspace");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("ledger.sqlite")).expect("repository"),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        let router = CommandRouter::default();
        register_workspace_commands(&router, &operations).expect("register commands");

        let bootstrap = router.invoke("app:bootstrap", json!({})).await.unwrap();
        assert_eq!(bootstrap["projects"], json!([]));
        assert_eq!(bootstrap["conversations"], json!([]));
        let layout = router.invoke("dock:get-layout", json!({})).await.unwrap();
        assert_eq!(layout["tiles"], json!([]));
        assert_eq!(layout["ptyCols"], 100);
        let settings = router
            .invoke("settings:set", json!({ "settings": { "locale": "en-US" } }))
            .await
            .expect("settings command");
        assert_eq!(settings["locale"], "en-US");
        assert_eq!(settings["agentApi"]["rateLimit"]["terminalPerMinute"], 30);

        operations
            .approve_workspace_path(workspace.to_str().unwrap())
            .await
            .expect("picker grant");
        let project = router
            .invoke(
                "projects:create",
                json!({ "input": { "name": "IPC project", "workspacePath": workspace } }),
            )
            .await
            .expect("create project command");
        let created_file = router
            .invoke(
                "workspace:create-file",
                json!({ "input": {
                    "projectId": project["id"], "parentPath": Value::Null, "name": "native.md"
                } }),
            )
            .await
            .expect("create a real workspace file through Tauri dispatch");
        assert_eq!(created_file["type"], "file");
        assert_eq!(created_file["relativePath"], "native.md");
        router
            .invoke(
                "artifact:write",
                json!({ "input": {
                    "projectId": project["id"], "path": created_file["path"],
                    "text": "# 原生 artifact\n\n已寫入。"
                } }),
            )
            .await
            .expect("write a real markdown artifact through Tauri dispatch");
        let preview = router
            .invoke(
                "artifact:read",
                json!({ "input": { "projectId": project["id"], "path": created_file["path"] } }),
            )
            .await
            .expect("read a real markdown artifact through Tauri dispatch");
        assert_eq!(preview["kind"], "markdown");
        assert_eq!(preview["text"], "# 原生 artifact\n\n已寫入。");
        let spreadsheet_path = workspace.join("book.csv");
        tokio::fs::write(&spreadsheet_path, "name,value\n內容,42\n")
            .await
            .unwrap();
        let spreadsheet = router
            .invoke(
                "artifact:read",
                json!({"input": {"projectId": project["id"], "path": spreadsheet_path}}),
            )
            .await
            .expect("read spreadsheet metadata through Tauri dispatch");
        assert_eq!(spreadsheet["kind"], "spreadsheet");
        assert_eq!(spreadsheet["metadata"]["sheets"][0]["rowCount"], 2);
        let workbook = router
            .invoke(
                "artifact:workbook-read",
                json!({"input": {"token": spreadsheet["workbookToken"]}}),
            )
            .await
            .expect("read cached workbook through Tauri dispatch");
        assert_eq!(workbook["format"], "csv");
        assert_eq!(workbook["sheets"][0]["cells"][2]["value"], "內容");
        let wrong_kind = router
            .invoke(
                "artifact:presentation-read",
                json!({"input": {"token": spreadsheet["workbookToken"]}}),
            )
            .await
            .expect_err("presentation token route enforces the Office model kind");
        assert_eq!(wrong_kind.error.message, "Artifact preview has expired.");
        let workspace_hits = router
            .invoke(
                "workspace:search",
                json!({ "input": { "projectId": project["id"], "query": "native" } }),
            )
            .await
            .expect("search the real workspace through Tauri dispatch");
        assert_eq!(workspace_hits.as_array().unwrap().len(), 1);
        assert_eq!(workspace_hits[0]["relativePath"], "native.md");

        let conversation = router
            .invoke(
                "conversations:create",
                json!({ "input": { "projectId": project["id"], "name": "IPC conversation" } }),
            )
            .await
            .expect("create conversation command");
        assert_eq!(conversation["projectId"], project["id"]);
        let bootstrap = router.invoke("app:bootstrap", json!({})).await.unwrap();
        assert_eq!(bootstrap["projects"].as_array().unwrap().len(), 1);
        assert_eq!(bootstrap["conversations"].as_array().unwrap().len(), 1);

        let missing = router
            .invoke("terminal:list", json!({ "projectId": project["id"] }))
            .await
            .expect_err("unrelated terminal command must not become a workspace mock");
        assert_eq!(missing.error.code, "COMMAND_UNAVAILABLE");
        let invalid = router
            .invoke(
                "search:global",
                json!({ "input": { "query": "x", "limit": 0 } }),
            )
            .await
            .expect_err("deep business validation must reach the renderer");
        assert_eq!(invalid.error.code, "INVALID_WORKSPACE_INPUT");
        assert_eq!(
            settings["voice"]["live"]["serverUrl"],
            Value::String("ws://127.0.0.1:7880".to_owned())
        );
    }

    #[tokio::test]
    async fn workspace_commands_worktree_checkpoint_reads_use_real_storage() {
        let root = TempDir::new().expect("tempdir");
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("ledger.sqlite")).expect("repository"),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        let (project, worktree, checkpoint) = {
            let repository = operations.repository_handle();
            let mut repository = repository.lock().unwrap();
            let project = repository
                .create_project(CreateProjectInput {
                    name: "IPC sandboxes".to_owned(),
                    workspace_path: root.path().to_string_lossy().into_owned(),
                })
                .unwrap();
            let worktree = repository
                .create_worktree(CreateWorktreeRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    project_id: project.id.clone(),
                    branch: "codex/ipc".to_owned(),
                    worktree_path: root.path().join("sandbox").to_string_lossy().into_owned(),
                    base_ref: "main".to_owned(),
                    permissions_preset: WorktreePermissionsPreset::Ask,
                })
                .unwrap();
            let checkpoint = repository
                .create_checkpoint(CreateCheckpointRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    turn_id: None,
                    conversation_id: None,
                    project_id: project.id.clone(),
                    worktree_id: Some(worktree.id.clone()),
                    phase: CheckpointPhase::Pre,
                    kind: CheckpointKind::WorktreeCommit,
                    status: CheckpointStatus::Active,
                    reference: Some("real-ref".to_owned()),
                    snapshot_path: None,
                    workspace_fingerprint: None,
                    file_count: 1,
                    size_bytes: 64,
                    partial: false,
                })
                .unwrap();
            (project, worktree, checkpoint)
        };

        let router = CommandRouter::default();
        register_workspace_commands(&router, &operations).expect("register commands");
        let worktrees = router
            .invoke("worktree:list", json!({"input": {"projectId": project.id}}))
            .await
            .expect("worktree list reads SQLite");
        assert_eq!(worktrees[0]["id"], worktree.id);
        assert_eq!(worktrees[0]["hasRunningTerminal"], false);
        let fetched = router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree.id}}),
            )
            .await
            .expect("worktree get reads SQLite");
        assert_eq!(fetched["worktreePath"], worktree.worktree_path);

        let checkpoints = router
            .invoke(
                "checkpoint:list",
                json!({"input": {"worktreeId": worktree.id, "conversationId": null}}),
            )
            .await
            .expect("checkpoint list reads SQLite");
        assert_eq!(checkpoints[0]["ref"], "real-ref");
        let fetched = router
            .invoke(
                "checkpoint:get",
                json!({"input": {"checkpointId": checkpoint.id}}),
            )
            .await
            .expect("checkpoint get reads SQLite");
        assert_eq!(fetched["phase"], "pre");

        let missing = uuid::Uuid::new_v4();
        assert_eq!(
            router
                .invoke("worktree:get", json!({"input": {"worktreeId": missing}}))
                .await
                .unwrap(),
            Value::Null
        );
        let create_error = router
            .invoke(
                "worktree:create",
                json!({"input": {"projectId": project.id, "branch": "codex/not-a-repo"}}),
            )
            .await
            .expect_err("real Git creation rejects the non-repository fixture");
        assert_eq!(create_error.error.code, "WORKSPACE_FILE_OPERATION_FAILED");
        let cleanup_missing = uuid::Uuid::new_v4();
        assert_eq!(
            router
                .invoke(
                    "worktree:cleanup",
                    json!({"input": {"worktreeId": cleanup_missing}}),
                )
                .await
                .expect("cleanup remains idempotent"),
            Value::Null
        );
        let invalid = router
            .invoke(
                "checkpoint:diff",
                json!({"input": {"checkpointId": "bad", "base": "working"}}),
            )
            .await
            .expect_err("the real checkpoint manager validates fixed-command input");
        assert_eq!(invalid.error.code, "INVALID_WORKSPACE_INPUT");
    }

    #[tokio::test]
    async fn workspace_commands_checkpoint_lifecycle_uses_real_native_manager() {
        let root = TempDir::new().expect("tempdir");
        let workspace = root.path().join("workspace");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::write(workspace.join("README.md"), "one\ntwo\nthree\n")
            .await
            .unwrap();
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("user-data/ledger.sqlite")).expect("repository"),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        let project = operations
            .repository_handle()
            .lock()
            .unwrap()
            .create_project(CreateProjectInput {
                name: "Checkpoint IPC".to_owned(),
                workspace_path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let router = CommandRouter::default();
        register_workspace_commands(&router, &operations).expect("register commands");
        let checkpoint = router
            .invoke(
                "checkpoint:create-explicit",
                json!({"input": {"projectId": project.id, "phase": "pre"}}),
            )
            .await
            .expect("create a real non-Git snapshot through Tauri");
        assert_eq!(checkpoint["kind"], "file-snapshot");

        tokio::fs::write(workspace.join("README.md"), "one\nTWO\nthree\n")
            .await
            .unwrap();
        let diff = router
            .invoke(
                "checkpoint:diff",
                json!({"input": {"checkpointId": checkpoint["id"], "base": "working"}}),
            )
            .await
            .expect("diff through Tauri");
        assert!(
            diff["files"][0]["diff"]
                .as_str()
                .unwrap()
                .contains("-two\n+TWO")
        );
        let preview = router
            .invoke(
                "checkpoint:restore-preview",
                json!({"input": {"checkpointId": checkpoint["id"]}}),
            )
            .await
            .expect("preview through Tauri");
        let hunk = router
            .invoke(
                "checkpoint:restore-hunk",
                json!({"input": {
                    "checkpointId": checkpoint["id"],
                    "filePath": "README.md",
                    "hunkIndex": 0,
                    "confirm": true,
                    "previewToken": preview["previewToken"],
                }}),
            )
            .await
            .expect("restore a server-selected hunk through Tauri");
        assert_eq!(hunk["status"], "active");
        assert_eq!(
            tokio::fs::read_to_string(workspace.join("README.md"))
                .await
                .unwrap(),
            "one\ntwo\nthree\n"
        );

        tokio::fs::write(workspace.join("README.md"), "changed\n")
            .await
            .unwrap();
        let preview = router
            .invoke(
                "checkpoint:restore-preview",
                json!({"input": {"checkpointId": checkpoint["id"]}}),
            )
            .await
            .unwrap();
        let restored = router
            .invoke(
                "checkpoint:restore",
                json!({"input": {
                    "checkpointId": checkpoint["id"],
                    "confirm": true,
                    "previewToken": preview["previewToken"],
                }}),
            )
            .await
            .expect("restore the whole snapshot through Tauri");
        assert_eq!(restored["status"], "restored");
        assert_eq!(
            tokio::fs::read_to_string(workspace.join("README.md"))
                .await
                .unwrap(),
            "one\ntwo\nthree\n"
        );

        for command in ["checkpoint:undo", "checkpoint:redo"] {
            let error = router
                .invoke(
                    command,
                    json!({"input": {
                        "conversationId": uuid::Uuid::new_v4(),
                        "confirm": true,
                        "previewToken": uuid::Uuid::new_v4(),
                    }}),
                )
                .await
                .expect_err("registered undo/redo reaches the real lifecycle");
            assert_eq!(error.error.code, "WORKSPACE_FILE_OPERATION_FAILED");
        }
    }
}
