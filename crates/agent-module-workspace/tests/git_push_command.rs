//! `workspace.gitPush`（模块私有写方法）的接线契约。
//!
//! 推送本身（`git::push_dir`）在 `git.rs` 有单测；这里钉**命令这一层**：
//!
//! 1. 方法在 `COMMANDS` 里声明、被 `handle` 认领；
//! 2. 走 `InvokeModuleOp` 的私有方法通道：`team_id` / `session_id` 必填，
//!    `directories` 只接受该工作区会话声明的目录；
//! 3. 推完回一条 `WorkspaceGitStatus`（`full:false`，按目录合并），成功时
//!    该目录 `ahead == 0`、`error == null`；远程分支确实被推进；
//! 4. 失败（没有上游）原因写在该目录快照的 `error` 里（"git push 失败：…"），
//!    而不是整条命令 `Err` —— 面板要按目录展示，别的目录还能正常推送。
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
        let path =
            std::env::temp_dir().join(format!("echo-ws-push-{tag}-{}-{nanos}", std::process::id()));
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

fn git_ok(cwd: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?} failed in {}", cwd.display());
}

fn git_out(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}",
        cwd.display()
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(cwd: &Path, message: &str) -> String {
    git_ok(
        cwd,
        &[
            "-c",
            "user.name=测试",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            message,
        ],
    );
    git_out(cwd, &["rev-parse", "HEAD"])
}

async fn save(state: &Arc<ModuleState>, directory: &str) {
    let session = json!({
        "id": "proj",
        "name": "Proj",
        "directories": [directory],
        "conversations": [{"id": "main", "name": "主对话", "legacy": true}],
    });
    call(
        state,
        commands::SAVE_SESSION,
        json!({"team_id": "t", "session": session}),
    )
    .await
    .expect("保存工作区会话");
}

fn git_status_events(events: &Arc<Mutex<Vec<(String, Value)>>>) -> Vec<Value> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| name == agent_module_workspace::events::BACKEND_EVENT)
        .filter_map(|(_, payload)| payload.get("WorkspaceGitStatus").cloned())
        .collect()
}

/// 成功路径：推送当前分支 → 远端引用推进、`WorkspaceGitStatus` 里 `ahead` 归零。
#[tokio::test]
async fn git_push_command_pushes_and_reports_status() {
    let tmp = TempDir::new("ok");
    let bare = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    git_ok(&bare, &["init", "-q", "--bare"]);
    git_ok(&repo, &["init", "-q", "-b", "main"]);
    git_ok(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    commit(&repo, "c1");
    git_ok(&repo, &["push", "-q", "-u", "origin", "main"]);
    let second = commit(&repo, "c2");

    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let state = state_with(&state_dir);
    let events = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = Arc::clone(&events);
        state.set_event_sink(Arc::new(move |event| {
            seen.lock()
                .unwrap()
                .push((event.name.clone(), event.payload));
        }));
    }
    save(&state, repo.to_str().unwrap()).await;

    call(
        &state,
        commands::GIT_PUSH,
        json!({
            "team_id": "t",
            "session_id": "proj",
            "directories": [repo.to_str().unwrap()],
        }),
    )
    .await
    .expect("gitPush 应返回 Ok");

    assert_eq!(
        git_out(&bare, &["rev-parse", "refs/heads/main"]),
        second,
        "推送后远端 main 应指向最新提交"
    );
    let statuses = git_status_events(&events);
    let last = statuses.last().expect("推完应发 WorkspaceGitStatus");
    assert_eq!(last["full"], json!(false));
    let dir = &last["directories"][0];
    assert_eq!(dir["directory"], json!(repo.to_str().unwrap()));
    assert_eq!(dir["ahead"], json!(0), "推完 ahead 应归零：{dir}");
    assert!(dir["error"].is_null(), "成功不应带 error：{dir}");
}

/// 没有上游：失败原因写在目录快照的 `error` 里，归约不因此丢行。
#[tokio::test]
async fn git_push_command_reports_missing_upstream_per_directory() {
    let tmp = TempDir::new("no-upstream");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_ok(&repo, &["init", "-q", "-b", "main"]);
    commit(&repo, "c1");

    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let state = state_with(&state_dir);
    let events = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = Arc::clone(&events);
        state.set_event_sink(Arc::new(move |event| {
            seen.lock()
                .unwrap()
                .push((event.name.clone(), event.payload));
        }));
    }
    save(&state, repo.to_str().unwrap()).await;

    call(
        &state,
        commands::GIT_PUSH,
        json!({
            "team_id": "t",
            "session_id": "proj",
            "directories": [repo.to_str().unwrap()],
        }),
    )
    .await
    .expect("目录级失败仍是 Ok（原因在快照的 error 里）");

    let statuses = git_status_events(&events);
    let last = statuses.last().expect("失败也应发 WorkspaceGitStatus");
    let error = last["directories"][0]["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(error.contains("git push 失败"), "error={error}");
    assert!(error.contains("上游分支"), "error={error}");
}
