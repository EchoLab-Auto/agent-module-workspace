//! 会话增删的**带回执**模块私有写方法：`workspace.saveSession` /
//! `workspace.deleteSession`（2026-12）。
//!
//! 背景（面板侧实际出现的三个 bug）：宿主命令 `SaveWorkspaceSession` /
//! `DeleteWorkspaceSession` 回 `Value::Null`，面板只能用「列表里有没有
//! `id === 'new'` 的条目」猜成功——而 Core 侧新建时 id 由 `slugify(name)`
//! 生成，那个条件永远不成立，于是**每次新建都必然在 8 秒后弹「操作超时」**。
//! 编辑保存更糟：目标本来就在列表里，任何一次无关广播都会被当成"保存成功"。
//!
//! 这份契约测试钉住的是接线层（语义本身由 `WorkspaceStore::upsert` /
//! `delete` 与既有测试承担）：
//!
//! 1. 两个方法在 `COMMANDS` 里声明、被 `handle` 认领；
//! 2. `saveSession` 回执带 **落盘后的会话**（含生成的 slug id）+ `result`，
//!    面板据此关表单、认领新条目，不必再猜；
//! 3. `created` / `updated` 的判定与「id 是否为空 / store 里是否已存在」一致；
//! 4. `deleteSession` 幂等：真删 → `deleted`，已不在 → `already_absent`
//!    （都是 `Ok`：第二个窗口不该看到红色失败）；
//! 5. `request_id` 原样回显（多窗口并发写只能靠它配对）；
//! 6. **不发 `Error` 后端事件**：失败由 `ModuleInvokeResult.error` 承载，
//!    成功也不该往历史里塞一条"已保存"（那是宿主命令 `mutate` 的老行为）；
//! 7. 失败（缺参 / 名称为空）走 `Err`，且 store 与磁盘都不变；
//! 8. 变更仍然触发 `workspace.changed`（面板列表的刷新靠它，不能因为换了
//!    通道就漏掉）。
//!
//! 全部使用进程私有临时目录，不读不写真实的 `echo-workspaces-*.json`。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use agent_module_workspace::commands::{self, handle};
use agent_module_workspace::{events, Config, ModuleState};

/// 每个测试独占一个临时目录（进程内并行 + 重复运行都不串）。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "echo-ws-session-ops-{tag}-{}-{nanos}",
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

/// 收集模块事件（`(name, payload)`）。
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

    fn count(&self, name: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(event, _)| event == name)
            .count()
    }

    /// `Error` 后端事件条数（成功路径必须为 0：否则面板会多弹一条提示）。
    fn backend_error_count(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(event, payload)| {
                event == events::BACKEND_EVENT && payload.get("Error").is_some()
            })
            .count()
    }
}

fn session_body(name: &str) -> Value {
    json!({
        "id": "",
        "name": name,
        "description": "",
        "directories": ["/srv/proj"],
    })
}

/// 1. 两个方法必须**声明**在 `COMMANDS` 里：宿主的命令分发只问声明过的名字，
///    漏声明 = 方法不可达（面板会收到「被声明但处理器没有认领它」以外的
///    更糟情况：`InvokeModuleOp` 直接找不到方法）。
#[test]
fn ops_are_declared_in_commands() {
    assert!(
        commands::COMMANDS.contains(&commands::SAVE_SESSION_OP),
        "{} 必须声明在 COMMANDS 里",
        commands::SAVE_SESSION_OP
    );
    assert!(
        commands::COMMANDS.contains(&commands::DELETE_SESSION_OP),
        "{} 必须声明在 COMMANDS 里",
        commands::DELETE_SESSION_OP
    );
    // 名字是**面板与模块之间的线协议**：改字面量等于换协议。
    assert_eq!(commands::SAVE_SESSION_OP, "workspace.saveSession");
    assert_eq!(commands::DELETE_SESSION_OP, "workspace.deleteSession");
}

/// 2 & 3. 新建回执带生成的 id + `result: created`；同 id 再存 → `updated`。
#[tokio::test]
async fn save_creates_with_generated_id_and_reports_updated_afterwards() {
    let dir = TempDir::new("save-create");
    let state = state_with(dir.path());
    let events = Events::default();
    events.install(&state);

    let created = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "team_id": "t", "session": session_body("Proj 项目"), "request_id": "req-1" }),
    )
    .await
    .expect("新建应成功");
    assert_eq!(created["result"], "created");
    assert_eq!(created["team_id"], "t");
    let id = created["workspace_id"]
        .as_str()
        .expect("回执必须带生成的 id");
    assert!(!id.is_empty(), "生成的 id 不能为空");
    assert_eq!(
        created["workspace"]["id"], created["workspace_id"],
        "回执里的会话 id 必须与 workspace_id 一致"
    );
    assert_eq!(created["workspace"]["name"], "Proj 项目");
    assert!(
        created["message"].as_str().unwrap_or("").contains("已创建"),
        "新建的话术应说明是创建：{:?}",
        created["message"]
    );
    // 5. request_id 原样回显。
    assert_eq!(created["request_id"], "req-1");

    // 同 id 再存 = 更新（面板的「编辑保存」走的正是这条）。
    let mut body = session_body("Proj 改名");
    body["id"] = json!(id);
    let updated = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "team_id": "t", "session": body }),
    )
    .await
    .expect("更新应成功");
    assert_eq!(updated["result"], "updated");
    assert_eq!(updated["workspace_id"], id);
    assert_eq!(updated["workspace"]["name"], "Proj 改名");
    assert!(
        updated.get("request_id").is_none(),
        "没给 request_id 就不该凭空回显一个"
    );

    // 8. 两次写都必须触发 `workspace.changed`（面板列表靠它刷新）。
    assert_eq!(
        events.count(events::CHANGED),
        2,
        "每次写都应有 workspace.changed"
    );
    // 6. 成功路径不发 Error 后端事件（宿主命令 mutate 的老行为，不再沿用）。
    assert_eq!(
        events.backend_error_count(),
        0,
        "成功路径不该往历史里塞 Error 帧"
    );
}

/// 业务拒绝是 **`Ok` + `result: "rejected"`**：Core 对 `Err` 统一回
/// `data:null`，那样回执里没有 `request_id`，面板配不上对，只能报「未收到
/// 可匹配回执」——用户最需要的那句原因就丢了。这里钉住"原话 + id 都在"。
#[tokio::test]
async fn save_rejection_is_ok_with_module_message() {
    let dir = TempDir::new("save-rejected");
    let state = state_with(dir.path());
    let events = Events::default();
    events.install(&state);

    let rejected = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({
            "team_id": "t",
            "session": session_body("   "),
            "request_id": "req-reject",
        }),
    )
    .await
    .expect("业务拒绝必须是 Ok（否则面板配不上对）");
    assert_eq!(rejected["result"], "rejected");
    assert_eq!(
        rejected["request_id"], "req-reject",
        "拒绝也要回显 request_id"
    );
    assert!(
        rejected["message"]
            .as_str()
            .unwrap_or("")
            .contains("名称不能为空"),
        "必须转述 store 的原话：{:?}",
        rejected["message"]
    );
    assert!(rejected["workspace"].is_null(), "拒绝时没有落盘结果");
    // store 与磁盘都没变（拒绝不能留下半条）。
    assert!(state.store("t").snapshot().0.is_empty());
    assert_eq!(events.count(events::CHANGED), 0, "拒绝不触发变更广播");
    assert_eq!(events.backend_error_count(), 0);
}

/// 6 & 7. 载荷本身写错（调用方的编程错误）才是 `Err`，且 store 与磁盘都不变。
#[tokio::test]
async fn save_bad_payload_is_err_and_leaves_store_untouched() {
    let dir = TempDir::new("save-fail");
    let state = state_with(dir.path());
    let events = Events::default();
    events.install(&state);

    // 缺 session 字段 / 缺 team_id → 各自明确报错。
    let err = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "team_id": "t" }),
    )
    .await
    .expect_err("缺 session 必须失败");
    assert!(err.contains("缺少 session"), "实际：{err}");
    let err = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "session": session_body("Proj") }),
    )
    .await
    .expect_err("缺 team_id 必须失败");
    assert!(err.contains("必须指定 team_id"), "实际：{err}");
    // 非字符串 request_id：明确报错而不是静默丢弃（否则面板只能等超时）。
    let err = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "team_id": "t", "session": session_body("Proj"), "request_id": 7 }),
    )
    .await
    .expect_err("非字符串 request_id 必须失败");
    assert!(err.contains("request_id 必须是字符串"), "实际：{err}");

    // 内存与磁盘都没被这些失败写入。
    let store = state.store("t");
    assert!(
        store.snapshot().0.is_empty(),
        "失败的写不能留下半条会话"
    );
    assert_eq!(events.count(events::CHANGED), 0, "失败不触发变更广播");
    // 6. 失败也不发 Error 帧：原因由 ModuleInvokeResult.error 承载。
    assert_eq!(events.backend_error_count(), 0);
}

/// 4. 删除幂等：`deleted` → `already_absent`，两者都是 `Ok`。
#[tokio::test]
async fn delete_is_idempotent_and_reports_already_absent() {
    let dir = TempDir::new("delete-idem");
    let state = state_with(dir.path());
    let events = Events::default();
    events.install(&state);

    let created = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "team_id": "t", "session": session_body("Proj") }),
    )
    .await
    .expect("新建应成功");
    let id = created["workspace_id"].as_str().unwrap().to_string();

    let deleted = call(
        &state,
        commands::DELETE_SESSION_OP,
        json!({ "team_id": "t", "workspace_id": id, "request_id": "del-1" }),
    )
    .await
    .expect("删除应成功");
    assert_eq!(deleted["result"], "deleted");
    assert_eq!(deleted["workspace_id"], id);
    assert_eq!(deleted["request_id"], "del-1");
    assert!(
        state.store("t").get(&id).is_none(),
        "删掉之后 store 里不能还有它"
    );

    // 第二个窗口再点一次：必须是 `Ok` + `already_absent`，不是红色失败。
    let again = call(
        &state,
        commands::DELETE_SESSION_OP,
        json!({ "team_id": "t", "workspace_id": id }),
    )
    .await
    .expect("重复删除应仍为 Ok");
    assert_eq!(again["result"], "already_absent");
    assert!(
        again["message"]
            .as_str()
            .unwrap_or("")
            .contains("不存在"),
        "应说明目标已不在：{:?}",
        again["message"]
    );

    // 只有第一次真的改了东西 → 只有一条 workspace.changed。
    assert_eq!(
        events.count(events::CHANGED),
        2,
        "新建 + 一次真删 = 两条广播（already_absent 不该再发）"
    );
    assert_eq!(events.backend_error_count(), 0);

    // 反过来说：already_absent 再点第三次仍然安静地 Ok。
    let third = call(
        &state,
        commands::DELETE_SESSION_OP,
        json!({ "team_id": "t", "workspace_id": id }),
    )
    .await
    .expect("幂等");
    assert_eq!(third["result"], "already_absent");
    assert_eq!(events.count(events::CHANGED), 2, "幂等路径不产生变更");
}

/// 7. 删除的缺参分支：`workspace_id` / `team_id` 缺失都是明确 `Err`。
#[tokio::test]
async fn delete_requires_ids() {
    let dir = TempDir::new("delete-args");
    let state = state_with(dir.path());

    let err = call(
        &state,
        commands::DELETE_SESSION_OP,
        json!({ "team_id": "t" }),
    )
    .await
    .expect_err("缺 workspace_id 必须失败");
    assert!(err.contains("缺少 workspace_id"), "实际：{err}");

    let err = call(
        &state,
        commands::DELETE_SESSION_OP,
        json!({ "workspace_id": "proj" }),
    )
    .await
    .expect_err("缺 team_id 必须失败");
    assert!(err.contains("必须指定 team_id"), "实际：{err}");

    let err = call(
        &state,
        commands::DELETE_SESSION_OP,
        json!({ "team_id": "t", "workspace_id": "proj", "request_id": ["x"] }),
    )
    .await
    .expect_err("非字符串 request_id 必须失败");
    assert!(err.contains("request_id 必须是字符串"), "实际：{err}");
}

/// 旧路仍在：宿主命令 `SaveWorkspaceSession` 依旧可达（其它宿主/老面板在用），
/// 且与新路**共用同一个** store 语义——不存在"两条路两套规则"。
#[tokio::test]
async fn legacy_host_commands_still_work_on_same_store() {
    let dir = TempDir::new("legacy");
    let state = state_with(dir.path());

    // 旧命令新建（回 Value::Null：这正是面板拿不到 id、只能超时的根因）。
    let out = call(
        &state,
        commands::SAVE_SESSION,
        json!({ "team_id": "t", "session": session_body("Proj") }),
    )
    .await
    .expect("旧的新建命令应仍然成功");
    assert!(out.is_null(), "宿主命令的回执就是 null（回执缺失的根因）");

    let (sessions, _) = state.store("t").snapshot();
    assert_eq!(sessions.len(), 1, "旧命令写进了同一个 store");
    let id = sessions[0].id.clone();

    // 新命令看得见旧命令写的数据（同一 store），并报 `updated`。
    let mut body = session_body("Proj 2");
    body["id"] = json!(id);
    let updated = call(
        &state,
        commands::SAVE_SESSION_OP,
        json!({ "team_id": "t", "session": body }),
    )
    .await
    .expect("新命令应成功");
    assert_eq!(updated["result"], "updated");

    // 旧命令删除仍然可用。
    let out = call(
        &state,
        commands::DELETE_SESSION,
        json!({ "team_id": "t", "id": id }),
    )
    .await
    .expect("旧的删除命令应仍然成功");
    assert!(out.is_null());
    assert!(state.store("t").get(&id).is_none());
}
