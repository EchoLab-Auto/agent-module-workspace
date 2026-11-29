//! `workspace.gitGraph`（模块私有读方法）的接线契约。
//!
//! 采集本身（`git::collect_dir_graph`）在 `git.rs` 里单测，这里只钉**接线**：
//!
//! 1. 方法在 `COMMANDS` 里声明、被 `handle` 认领（宿主按模块 id 分发时找得到）；
//! 2. 回执**一定**带 `request_id`——面板并发请求两个目录时只能靠它配对
//!    （`ModuleInvokeResult` 本身不回显 id）；
//! 3. 目录级失败（不是仓库 / 跨机 / 会话不存在 / 不属于本会话）走 `Ok` + `error`
//!    而不是 `Err`：`Err` 的回执没有 id，面板只能等 12s 超时；
//! 4. 目录必须属于该工作区会话（否则等于开放任意路径的 `git log`）；
//! 5. 成功路径不发任何后端 `Error` 事件（否则面板会同时弹 toast 和显示空图）。
//!
//! 全部使用进程私有临时目录与临时 git 仓库，不碰真实工作区文档。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use agent_module_workspace::commands::{self, handle};
use agent_module_workspace::{Config, ModuleState};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "echo-ws-graph-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn state_with(dir: &Path) -> Arc<ModuleState> {
    let state = Arc::new(ModuleState::new(Config {
        state_dir: dir.to_string_lossy().into_owned(),
    }));
    state.attach_self();
    state
}

async fn call(state: &Arc<ModuleState>, name: &str, payload: Value) -> Result<Value, String> {
    handle(state, name, payload)
        .await
        .expect("本模块应认领该命令")
}

/// 建一个带 n 条提交的临时仓库（身份内联，不依赖全局 git 配置）。
fn repo_with_commits(tag: &str, commits: usize) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "echo-ws-graph-repo-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q", "-b", "main"]);
    for index in 0..commits {
        git(&[
            "-c",
            "user.name=测试",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            &format!("c{index}"),
        ]);
    }
    root
}

/// 收集模块事件（只看有没有发 `Error`）。
#[derive(Clone, Default)]
struct Events {
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Events {
    fn install(&self, state: &Arc<ModuleState>) {
        let seen = Arc::clone(&self.seen);
        state.set_event_sink(Arc::new(move |event| {
            seen.lock()
                .unwrap()
                .push((event.name.clone(), event.payload));
        }));
    }

    fn backend_error_count(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(event, payload)| {
                event == agent_module_workspace::events::BACKEND_EVENT
                    && payload.get("Error").is_some()
            })
            .count()
    }
}

fn session_with(directory: &str) -> Value {
    json!({
        "id": "proj",
        "name": "Proj",
        "directories": [directory],
        "conversations": [{"id": "main", "name": "主对话", "legacy": true}],
    })
}

async fn save(state: &Arc<ModuleState>, session: Value) {
    call(
        state,
        commands::SAVE_SESSION,
        json!({ "team_id": "t", "session": session }),
    )
    .await
    .expect("保存工作区会话");
}

async fn graph(state: &Arc<ModuleState>, payload: Value) -> Result<Value, String> {
    let mut body = payload;
    let object = body.as_object_mut().expect("payload 必须是对象");
    object.insert("team_id".into(), json!("t"));
    object
        .entry("session_id")
        .or_insert_with(|| json!("proj"));
    call(state, commands::GIT_GRAPH, body).await
}

/// 方法已声明 + 已认领；回执带 `request_id`、提交顺序与拓扑正确。
#[tokio::test]
async fn graph_command_returns_paired_payload() {
    assert_eq!(commands::GIT_GRAPH, "workspace.gitGraph");
    assert!(
        commands::COMMANDS.contains(&commands::GIT_GRAPH),
        "未在 COMMANDS 里声明 = 宿主按模块 id 分发时找不到归属"
    );
    let state_dir = TempDir::new("state-ok");
    let repo = repo_with_commits("ok", 3);
    let state = state_with(state_dir.path());
    save(&state, session_with(repo.to_str().unwrap())).await;
    let events = Events::default();
    events.install(&state);

    let data = graph(
        &state,
        json!({"directory": repo.to_str().unwrap(), "request_id": "g-1"}),
    )
    .await
    .expect("读提交图应成功");
    assert_eq!(data["request_id"], "g-1", "request_id 必须原样回显：{data}");
    assert_eq!(data["is_repo"], true);
    assert_eq!(data["branch"], "main");
    assert!(data["head"].as_str().is_some_and(|h| !h.is_empty()));
    assert!(data["error"].is_null(), "成功路径不该带 error：{data}");
    let commits = data["commits"].as_array().expect("commits 数组");
    assert_eq!(commits.len(), 3);
    // 新 → 旧：每条的第一个父提交就是下一条。
    assert_eq!(commits[0]["parents"][0], commits[1]["hash"]);
    assert_eq!(commits[1]["parents"][0], commits[2]["hash"]);
    assert_eq!(commits[0]["subject"], "c2");
    assert_eq!(commits[0]["author"], "测试");
    assert_eq!(data["truncated"], false);
    assert_eq!(events.backend_error_count(), 0, "成功路径不得发错误事件");
}

/// `limit` 生效并回 `truncated`（面板「再取更多」的依据）。
#[tokio::test]
async fn graph_command_honours_limit_and_truncation() {
    let state_dir = TempDir::new("state-limit");
    let repo = repo_with_commits("limit", 4);
    let state = state_with(state_dir.path());
    save(&state, session_with(repo.to_str().unwrap())).await;

    let data = graph(
        &state,
        json!({"directory": repo.to_str().unwrap(), "limit": 2, "request_id": "g-2"}),
    )
    .await
    .expect("读提交图应成功");
    assert_eq!(data["commits"].as_array().unwrap().len(), 2);
    assert_eq!(data["truncated"], true);

    // 翻页：skip 跳过前两条，拿到更老的两条（顺序不变）。
    let page2 = graph(
        &state,
        json!({"directory": repo.to_str().unwrap(), "limit": 2, "skip": 2, "request_id": "g-3"}),
    )
    .await
    .expect("读第二页应成功");
    assert_eq!(page2["request_id"], "g-3");
    assert_eq!(page2["commits"].as_array().unwrap().len(), 2);
    assert_eq!(page2["commits"][0]["subject"], "c1");
    assert_eq!(page2["commits"][1]["subject"], "c0");
}

/// 不是仓库：`Ok` + `is_repo=false` + 原因（面板立刻显示，不用等超时）。
#[tokio::test]
async fn graph_command_reports_non_repo_as_data() {
    let state_dir = TempDir::new("state-nonrepo");
    let plain = TempDir::new("plain-dir");
    let state = state_with(state_dir.path());
    save(&state, session_with(plain.path().to_str().unwrap())).await;

    let data = graph(
        &state,
        json!({"directory": plain.path().to_str().unwrap(), "request_id": "g-4"}),
    )
    .await
    .expect("目录级失败仍是 Ok");
    assert_eq!(data["request_id"], "g-4");
    assert_eq!(data["is_repo"], false);
    let error = data["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("不是 git 仓库") || error.contains("无法执行 git"),
        "unexpected: {error}"
    );
}

/// 目录不在该会话的目录集合里：拒绝（否则等于开放任意路径的 `git log`）。
#[tokio::test]
async fn graph_command_rejects_directory_outside_session() {
    let state_dir = TempDir::new("state-foreign");
    let repo = repo_with_commits("foreign", 1);
    let other = TempDir::new("other-dir");
    let state = state_with(state_dir.path());
    save(&state, session_with(repo.to_str().unwrap())).await;

    let data = graph(
        &state,
        json!({"directory": other.path().to_str().unwrap(), "request_id": "g-5"}),
    )
    .await
    .expect("越界目录仍是 Ok（带原因）");
    assert_eq!(data["request_id"], "g-5");
    assert!(
        data["error"].as_str().unwrap_or_default().contains("不属于"),
        "data: {data}"
    );
    assert_eq!(data["is_repo"], false);
}

/// 会话不存在：同样是 `Ok` + 原因（面板刚删掉会话时点刷新很常见）。
#[tokio::test]
async fn graph_command_reports_missing_workspace() {
    let state_dir = TempDir::new("state-missing");
    let state = state_with(state_dir.path());
    let data = graph(
        &state,
        json!({"directory": "/tmp", "session_id": "ghost", "request_id": "g-6"}),
    )
    .await
    .expect("会话不存在仍是 Ok");
    assert_eq!(data["request_id"], "g-6");
    assert!(
        data["error"].as_str().unwrap_or_default().contains("不存在"),
        "data: {data}"
    );
}

/// 跨机目录：明确拒绝（对端采集需要新的联邦查询类型，这一版没有）。
#[tokio::test]
async fn graph_command_rejects_remote_directory() {
    let state_dir = TempDir::new("state-remote");
    let state = state_with(state_dir.path());
    save(
        &state,
        json!({
            "id": "proj",
            "name": "Proj",
            "directories": [{"path": "/srv/remote", "node": "gpu"}],
        }),
    )
    .await;

    let data = graph(
        &state,
        json!({"directory": "/srv/remote", "request_id": "g-7"}),
    )
    .await
    .expect("跨机目录仍是 Ok");
    assert_eq!(data["request_id"], "g-7");
    assert!(
        data["error"]
            .as_str()
            .unwrap_or_default()
            .contains("跨机目录"),
        "data: {data}"
    );
}

/// 缺 `team_id` 是**调用方**的错误：没有默认人格，`Err` 比静默用默认值安全。
#[tokio::test]
async fn graph_command_requires_team_id() {
    let state_dir = TempDir::new("state-noteam");
    let state = state_with(state_dir.path());
    let error = handle(
        &state,
        commands::GIT_GRAPH,
        json!({"session_id": "proj", "directory": "/tmp"}),
    )
    .await
    .expect("本模块应认领该命令")
    .expect_err("缺 team_id 必须失败");
    assert!(error.contains("team_id"), "error: {error}");
}

/// 缺 `directory` / `session_id`：`Err`（面板 bug，不是目录级失败）。
#[tokio::test]
async fn graph_command_requires_directory_and_session() {
    let state_dir = TempDir::new("state-params");
    let state = state_with(state_dir.path());
    let no_dir = graph(&state, json!({"request_id": "g-8"}))
        .await
        .expect_err("缺 directory 必须失败");
    assert!(no_dir.contains("directory"), "error: {no_dir}");
}
