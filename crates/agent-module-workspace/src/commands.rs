//! 工作区命令域（`Contribution::Command` 实现）+ 工具调用入口。
//!
//! 这 7 条命令原本是宿主 `echo-agent` 里的 `impl Agent` 方法，后来搬进内置
//! 模块，现在搬进**独立仓库**。搬动改变了三件事，都不改变对外语义：
//!
//! 1. **载荷解析**：不再重建宿主的 `BackendCommand`（那要依赖 Core crate，
//!    形成包级循环），改成直接读 JSON 字段——字段名与线格式逐字一致。
//! 2. **store**：模块自己拥有（per-persona，落盘在 `[module.config] state_dir`）。
//! 3. **事件**：宿主侧发布（`emit`）变成模块发**模块事件**（见 `lib.rs` 的
//!    协议说明），由宿主翻译成 `BackendEvent` 与会话子系统动作。
//!
//! 另有 5 条**模块私有方法**（[`OVERVIEW`] / [`DELETE_CONVERSATION`] /
//! [`GIT_GRAPH`] / [`SAVE_SESSION_OP`] / [`DELETE_SESSION_OP`]）：不走
//! 宿主 `BackendCommand` 词汇表，面板经通用调用通道
//! `InvokeModuleOp { module, method, payload }` 点名调用，结果作为
//! `ModuleInvokeResult.data` 原样返回——宿主只搬运，不认识 `workspaces` /
//! `conversations` 这些字段。
//!
//! ## 写操作为什么有两条路（2026-12）
//!
//! 会话增删**曾经只有** [`SAVE_SESSION`] / [`DELETE_SESSION`] 两条宿主命令，
//! 它们回 `Value::Null`：面板发出去就再也拿不到「成没成、为什么不成」，只能
//! 靠列表广播猜（新建时 Core 生成的 slug id 面板根本预知不到，于是必然"超时"）。
//! 现在面板改走 [`SAVE_SESSION_OP`] / [`DELETE_SESSION_OP`]：同一条通用调用
//! 通道、回执带 `request_id` + 业务结果 + 落盘后的会话。
//!
//! 旧的两条宿主命令**保留**（线协议词汇表不动、其它宿主还能用），只是本仓的
//! 面板不再发它们；两条路的 store 语义完全一致（都进 [`WorkspaceStore::upsert`]
//! / [`WorkspaceStore::delete`]），所以不会出现"同一动作两套规则"。
//!
//! `team_id` 语义仍是**必填**（去主智能体后没有默认人格），缺失即报错。

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::files;
use crate::git::collect_dir_git;
use crate::store::{ConversationEntryRemoval, WorkspaceStore};
use crate::wire::{
    BrowseRoot, WorkspaceDirectory, WorkspaceFileEntry, WorkspaceGitGraph, WorkspaceGitInfo,
    WorkspaceSessionInfo,
};
use crate::ModuleState;

/// 本模块处理的命令（`Contribution::Command` 的 `name`）。
///
/// 前 8 条是**面板线协议命令**；接着 2 条是**宿主内部命令**（面板不发它们）：
/// 宿主原本直接调 store 的两个动作（会话级 API 覆盖的持久化、供应商改名传播）
/// 现在跨了仓库边界，只能经命令通道回来。最后 6 条是**模块私有方法**
/// （[`OVERVIEW`] / [`DELETE_CONVERSATION`] / [`GIT_GRAPH`] / [`GIT_PUSH`] /
/// [`SAVE_SESSION_OP`] / [`DELETE_SESSION_OP`]）：面板经通用调用通道点名调用，
/// 宿主协议不新增变体。
pub const COMMANDS: [&str; 16] = [
    REQUEST_SESSIONS,
    SAVE_SESSION,
    DELETE_SESSION,
    ACTIVATE_SESSION,
    REQUEST_GIT_STATUS,
    FETCH_GIT,
    REQUEST_FILES,
    REQUEST_BROWSE_DIRECTORIES,
    // ── 宿主内部命令（见模块文档）──
    SET_CONVERSATION_API_PROFILE,
    RENAME_API_PROFILE,
    // ── 模块私有方法（通用调用通道 `InvokeModuleOp`）──
    OVERVIEW,
    DELETE_CONVERSATION,
    GIT_GRAPH,
    GIT_PUSH,
    SAVE_SESSION_OP,
    DELETE_SESSION_OP,
];

// 每个命令名单独具名导出：宿主（Core）要按名字分发其中两条内部命令，
// 写裸字面量拼错的表现是「命令成功但什么都没改」——不报错。常量让拼错变成
// 编译错误。数组顺序与名字的对应关系也由这里保证，不必靠人工核对。
/// 面板请求：列出工作区会话。
pub const REQUEST_SESSIONS: &str = "RequestWorkspaceSessions";
/// 面板请求：新增/更新工作区会话。
pub const SAVE_SESSION: &str = "SaveWorkspaceSession";
/// 面板请求：删除工作区会话。
pub const DELETE_SESSION: &str = "DeleteWorkspaceSession";
/// 面板请求：激活工作区会话。
pub const ACTIVATE_SESSION: &str = "ActivateWorkspaceSession";
/// 面板请求：工作区 git 状态。
pub const REQUEST_GIT_STATUS: &str = "RequestWorkspaceGitStatus";
/// 面板请求：让工作区目录执行 `git fetch`，然后回一份刷新后的 git 状态。
///
/// 与 [`REQUEST_GIT_STATUS`] **分成两条命令**（而不是给它加一个 `fetch: true`
/// 开关）：那条是纯读（本地子进程、5s 封顶），这条会连远端、改
/// `.git/FETCH_HEAD`（45s 封顶）。混在一起的三个后果见 Core 侧
/// `BackendCommand::FetchWorkspaceGit` 的文档——最实际的一条是只读面板身份
/// 会连带获得网络写能力。
pub const FETCH_GIT: &str = "FetchWorkspaceGit";
/// 面板请求：工作区文件列表。
pub const REQUEST_FILES: &str = "RequestWorkspaceFiles";
/// 面板请求：可浏览的目录根。
pub const REQUEST_BROWSE_DIRECTORIES: &str = "RequestBrowseDirectories";
/// 宿主内部：设置某条对话的会话级 API 覆盖。
pub const SET_CONVERSATION_API_PROFILE: &str = "WorkspaceSetConversationApiProfile";
/// 宿主内部：供应商改名向各会话的覆盖值传播。
pub const RENAME_API_PROFILE: &str = "WorkspaceRenameApiProfile";
/// **模块私有只读方法**：工作区概览（工作区数 / 对话数 / 目录数）。
///
/// 点分小写 = 模块自己的词汇。面板经 `InvokeModuleOp.method` 点名调用，
/// 宿主不认识它，也不需要在 `BackendCommand` 里加变体或特判模块 id。
pub const OVERVIEW: &str = "workspace.overview";

/// **模块私有写方法**：删除一条对话**入口**（保留其聊天历史）。
///
/// 与 [`OVERVIEW`] 同一条通用调用通道（`InvokeModuleOp` → `ModuleInvokeResult`），
/// 宿主协议不新增变体。语义全部由
/// [`WorkspaceStore::delete_conversation_entry`](crate::store::WorkspaceStore::delete_conversation_entry)
/// 承担：只删入口（**不发**历史清理钩子）、幂等、落盘成功才提交、拒绝最后一条、
/// 通道身份退役。
pub const DELETE_CONVERSATION: &str = "workspace.deleteConversation";

/// **模块私有写方法**：新建 / 更新工作区会话，回执带**落盘后**的会话。
///
/// 存在的理由只有一个：**回执**。[`SAVE_SESSION`] 回 `Value::Null`，面板发出
/// 去就只剩"猜"——新建时 id 由 Core 侧 `slugify(name)` 生成，面板在广播到达
/// 前根本不知道它会叫什么，于是只能靠超时收场（2026-12 实测：工作区建成了、
/// 卡片也出现了，8 秒后照样弹「操作超时」）。
///
/// ## 语义
///
/// - `session` 必填，形状与 [`SAVE_SESSION`] 的 `session` **逐字相同**
///   （同一个 [`WorkspaceStore::upsert`]，不复制规则）；
/// - `result` = `created` / `updated` / `rejected`（业务拒绝，见下）。
///   `created` 的判定在调用前按「id 是否为空 / store 里是否已存在」做出——与
///   store 生成 slug 的条件一致，面板据此决定「关表单」还是「就地更新卡片」；
/// - `workspace` = store 返回的会话（**含生成的 id**，面板靠它认领新条目）；
/// - **不额外发 `Error` 事件**：结果已由回执承载，再发一条会让面板同时弹
///   toast + 显示失败条（与 [`DELETE_CONVERSATION`] 的取舍一致）；
/// - **业务拒绝是 `Ok`**：名称为空 / 目录超限 / 拒绝复用已退役通道 / 落盘失败
///   都回 `result: "rejected"` + 模块原话。走 `Err` 的话 Core 会回 `data:null`，
///   回执里没有 `request_id`，面板配不上对、只能显示「未收到可匹配回执」——
///   用户最需要的正是那句原因。只有**载荷本身写错**（缺 `team_id` / 缺
///   `session` / `request_id` 非字符串）才 `Err`，那是调用方的编程错误；
/// - `request_id` 原样回显，面板按它配对（多窗口并发写时只能靠它）。
pub const SAVE_SESSION_OP: &str = "workspace.saveSession";

/// **模块私有写方法**：删除工作区会话（幂等），回执带业务结果。
///
/// - `deleted` → 真的删掉了（`Ok`）；
/// - `already_absent` → 目标已不在（**`Ok`，不是错误**）：多窗口各点一次删除
///   时，第二个窗口看到的不该是红色失败，而是"已经没了"；
/// - 落盘失败 → `result: "rejected"` + 模块原话（`Ok`，理由见 [`SAVE_SESSION_OP`]）；
///   缺参（`team_id` / `workspace_id` / 非法 `request_id`）→ `Err`，那是调用方
///   的编程错误。任何失败路径的内存与磁盘都不变
///   （[`WorkspaceStore::delete`] 的候选文档语义）。
///
/// 与 [`DELETE_CONVERSATION`] 一样**不发** `Error` 帧：结果由回执承载。
pub const DELETE_SESSION_OP: &str = "workspace.deleteSession";

/// **模块私有读方法**：某目录的提交图（面板「Git 图」视图，2026-11）。
///
/// ## 为什么走通用调用通道，而不是新开一条 `BackendCommand`
///
/// 提交图是**纯读、只给面板看**的能力：模型不需要它（工具表里没有这一项），
/// 别的宿主也不需要。为它在宿主协议里加一对 `BackendCommand` / `BackendEvent`
/// 变体，意味着 Core 仓要跟着发版——而 `InvokeModuleOp` 本来就是"模块对面板
/// 开放的能力"的通道（`workspace.overview` / `workspace.deleteConversation`
/// 已在这条路上跑），一次请求一次回执，形状正合适。
///
/// 代价：回执没有 `request_id`（`ModuleInvokeResult` 只回显 module/method），
/// 而面板可能同时对两个目录要图。所以 `request_id` 走**载荷**，模块原样
/// 塞进返回的 JSON 里——面板按它配对，不靠"方法名唯一"这种一并发就崩的假设。
pub const GIT_GRAPH: &str = "workspace.gitGraph";

/// **模块私有写方法**：对选定工作区目录执行 `git push`（面板 git 状态卡的
/// 「推送」按钮，2026-12）。
///
/// ## 为什么也走 `InvokeModuleOp`
///
/// 与 [`GIT_GRAPH`] 同一条通用调用通道：推送是**只给面板用**的能力，模型
/// 不需要也不能触发它（`InvokeModuleOp` 在宿主侧是 Frontend-only 的，见
/// `command_clearance`），不必为它在 Core 线协议里新增 `BackendCommand`。
/// 目录级结果仍复用 `WorkspaceGitStatus` 事件回推（与 `FetchWorkspaceGit`
/// 同一套：失败原因写进该目录的 `error`，成功后 `ahead` 归零）。
pub const GIT_PUSH: &str = "workspace.gitPush";

/// `workspace` 工具的调用入口名（宿主把工具调用转发到这里）。
///
/// 为什么单独一个名字：工具不是线协议命令（面板不会发它），但**调用通道**
/// 与命令域相同（`ModuleHost` 的命令分发），所以复用一个显式命名，避免与
/// 7 条真命令混淆。
/// 7 条真命令混淆。
pub const TOOL_CALL: &str = "WorkspaceToolCall";

/// 处理一条命令；`None` = 不归本模块管（宿主继续找别人）。
pub async fn handle(
    state: &Arc<ModuleState>,
    name: &str,
    payload: Value,
) -> Option<Result<Value, String>> {
    // 工具调用单独一路（不属于线协议命令域）。
    if name == TOOL_CALL {
        return Some(crate::tool::call(state, payload).await);
    }
    // **先认领再解析**：契约上 `None` = 不归本模块管。与本域无关的载荷畸形
    // 本应"不是我的事"，不能被认领成一个错误。
    if !COMMANDS.contains(&name) {
        return None;
    }
    let team_id = payload
        .get("team_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let outcome = match name {
        "RequestWorkspaceSessions" => request_sessions(state, team_id.as_deref()),
        "SaveWorkspaceSession" => save_session(state, team_id.as_deref(), &payload),
        "DeleteWorkspaceSession" => delete_session(state, team_id.as_deref(), &payload),
        "ActivateWorkspaceSession" => activate_session(state, team_id.as_deref(), &payload),
        "RequestWorkspaceGitStatus" => git_status(state, team_id.as_deref(), &payload).await,
        "FetchWorkspaceGit" => fetch_git(state, team_id.as_deref(), &payload).await,
        "RequestWorkspaceFiles" => files_list(state, team_id.as_deref(), &payload).await,
        "RequestBrowseDirectories" => browse(state, &payload).await,
        "WorkspaceSetConversationApiProfile" => {
            set_conversation_api_profile(state, team_id.as_deref(), &payload)
        }
        "WorkspaceRenameApiProfile" => rename_api_profile(state, team_id.as_deref(), &payload),
        // 模块私有方法：**不经** `team_id` 的 Option 归一化，缺/空要给出
        // 与宿主内部命令相同的明确错误（没有默认人格）。
        other if other == OVERVIEW => overview(state, &payload),
        // 模块私有写方法：与概览同一条通道，但**会**改工作区文档（只删入口）。
        other if other == DELETE_CONVERSATION => delete_conversation_entry(state, &payload),
        // 模块私有读方法：提交图（跑一条 `git log`，纯读）。
        other if other == GIT_GRAPH => git_graph(state, &payload).await,
        // 模块私有写方法：推送当前分支到上游（连远端、改远端跟踪引用）。
        other if other == GIT_PUSH => git_push(state, team_id.as_deref(), &payload).await,
        other if other == SAVE_SESSION_OP => save_session_op(state, &payload),
        other if other == DELETE_SESSION_OP => delete_session_op(state, &payload),
        other => {
            return Some(Err(format!("命令 {other} 被声明但处理器没有认领它")));
        }
    };
    Some(outcome)
}

// ── 命令实现 ─────────────────────────────────────────────────────────────

/// 读快照并广播（`RequestWorkspaceSessions`）。
fn request_sessions(state: &ModuleState, team_id: Option<&str>) -> Result<Value, String> {
    let store = store_or_err(state, team_id)?;
    let (sessions, active) = store.snapshot();
    let active_conversation = store.active_pair().map(|(_, conv)| conv.id);
    state.emit_backend(json!({
        "WorkspaceSessions": {
            "team_id": team_id,
            "sessions": sessions,
            "active": active,
            "active_conversation": active_conversation,
        }
    }));
    Ok(Value::Null)
}

/// 新建/更新会话（`SaveWorkspaceSession`）。
fn save_session(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let session: WorkspaceSessionInfo = match payload.get("session") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| format!("SaveWorkspaceSession 的 session 解析失败: {e}"))?,
        None => return Err("SaveWorkspaceSession 缺少 session".into()),
    };
    mutate(state, team_id, |store| {
        store
            .upsert(session)
            .map(|saved| format!("工作区会话已保存：{}（{}）", saved.name, saved.id))
    })
}

/// 删除会话（`DeleteWorkspaceSession`）。
fn delete_session(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "DeleteWorkspaceSession 缺少 id".to_string())?
        .to_string();
    mutate(state, team_id, move |store| match store.delete(&id) {
        Ok(true) => Ok(format!("工作区会话已删除：{id}")),
        Ok(false) => Err(format!("工作区会话 {id} 不存在")),
        Err(message) => Err(message),
    })
}

/// 激活/取消激活（`ActivateWorkspaceSession`）。
fn activate_session(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let conversation = payload
        .get("conversation")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // 激活 = 进入项目对话：通道会话注册 + 列表广播由**宿主**在收到
    // `workspace.changed` 事件时完成（模块不认识"会话通道"），这里只报回执。
    let message = match (&id, &conversation) {
        (Some(id), Some(conv)) => format!("已激活工作区会话：{id}（对话 {conv}）"),
        (Some(id), None) => format!("已激活工作区会话：{id}"),
        (None, _) => "已取消工作区会话激活".into(),
    };
    mutate(state, team_id, move |store| {
        store.set_active(id, conversation).map(|()| message)
    })
}

/// 宿主内部：把会话级 API 覆盖写进对应工作区对话（`profile` 空 = 清除）。
///
/// 为什么是命令而不是让宿主直接写：store 在模块里（独立仓库），宿主只读镜像，
/// 写入必须回到唯一写者。`session_id` 是**工作区通道** id
/// （`local:workspace:<ws>[/<conv>]:<user>`），解析规则同模块侧。
fn set_conversation_api_profile(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let session_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "WorkspaceSetConversationApiProfile 缺少 session_id".to_string())?;
    let profile = payload
        .get("profile")
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty());
    let Some((ws_id, conv_id)) = crate::store::parse_workspace_channel(session_id) else {
        // 非工作区通道：静默成功（宿主侧也是"直接跳过"）。
        return Ok(Value::Null);
    };
    let store = store_or_err(state, team_id)?;
    match conv_id.as_deref() {
        Some(conv_id) => store.set_conversation_api_profile(&ws_id, conv_id, profile)?,
        // legacy 裸通道：按 `legacy == true` 定位（不猜 id=="main"）。
        None => store.set_legacy_conversation_api_profile(&ws_id, profile)?,
    };
    Ok(Value::Null)
}

/// 宿主内部：供应商改名后传播到全部工作区对话的 `api_profile` 引用。
fn rename_api_profile(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let from = payload
        .get("from")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "WorkspaceRenameApiProfile 缺少 from".to_string())?;
    let to = payload
        .get("to")
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty());
    let store = store_or_err(state, team_id)?;
    let changed = store.rename_api_profile(from, to)?;
    Ok(json!({ "changed": changed }))
}

/// 工作区概览（模块私有只读方法 [`OVERVIEW`]）。
///
/// 这是「模块私有操作」的样板：宿主协议里**没有**对应变体，宿主也**不认识**
/// 返回字段。面板发
/// `{"InvokeModuleOp":{"module":"echo-agent.workspace","method":"workspace.overview","payload":{…}}}`
/// ——Core 按 `module` 找到本模块、按 `method` 走通用命令分发，把 `Ok` / `Err`
/// 包成 `ModuleInvokeResult`；模块只负责语义。
///
/// ## 语义（低风险的来源）
///
/// - `team_id` **必填**（缺失 / 空串 → `Err`，绝不回落到默认人格）；
/// - **只读一次** [`WorkspaceStore::snapshot`]：工作区、对话、目录计数与
///   `active` 全部来自同一份内存快照，不会出现"计数含新工作区、active 还是
///   旧的"这种跨读拼接；
/// - **不扫文件系统**：不跑 git、不列目录、不做 canonicalize；远程目录只按
///   声明计数（`remote_directories`），不发起联邦查询；
/// - **不写盘、不改历史**：新 team 的 store 只读已有文档（缺失 = 空文档），
///   落盘只发生在后续变更命令；概览不会物化惰性主对话；
/// - `request_id` 原样回显（若提供）：`ModuleInvokeResult` 只回显
///   `module` / `method`，并发调用的请求级配对只能靠模块把调用方 id 带回。
///   非字符串的 `request_id` 明确报错，不做静默丢弃（调用方会永远等）。
fn overview(state: &ModuleState, payload: &Value) -> Result<Value, String> {
    let team_id = payload
        .get("team_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{OVERVIEW} 必须指定 team_id（没有默认智能体）"))?;
    let request_id = match payload.get("request_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if id.is_empty() => None,
        Some(Value::String(id)) => Some(id.as_str()),
        Some(_) => return Err(format!("{OVERVIEW} 的 request_id 必须是字符串")),
    };
    let store = state.store(team_id);
    // 单次快照：下面所有派生量都只读这一份，不再二次读 store。
    let (sessions, active) = store.snapshot();
    let mut conversations = 0usize;
    let mut directories = 0usize;
    let mut remote_directories = 0usize;
    for session in &sessions {
        // 对话计数用**读视图**：空列表 = 存量主对话（`legacy: true`），
        // 与面板/宿主看到的对话数一致（`conversations_view` 是唯一规则）。
        conversations += crate::store::conversations_view(session).len();
        directories += session.directories.len();
        remote_directories += session
            .directories
            .iter()
            .filter(|directory| directory.is_remote())
            .count();
    }
    let mut out = json!({
        "team_id": team_id,
        "workspaces": sessions.len(),
        "conversations": conversations,
        "directories": directories,
        "remote_directories": remote_directories,
        "active": active,
    });
    if let Some(request_id) = request_id {
        out["request_id"] = json!(request_id);
    }
    Ok(out)
}

/// 删除对话入口（模块私有写方法 [`DELETE_CONVERSATION`]）。
///
/// 与 [`OVERVIEW`] 同一条通用调用通道（`InvokeModuleOp` → `ModuleInvokeResult`），
/// 宿主协议不新增 `BackendCommand` 变体。语义由
/// [`WorkspaceStore::delete_conversation_entry`](crate::store::WorkspaceStore::delete_conversation_entry) 承担：
///
/// - **只删入口**：不发 `workspace.conversation_deleted`（宿主的历史清理钩子），
///   聊天历史原样保留；
/// - **幂等**：目标已不在 → `result: "already_absent"`（`Ok`，不是错误）；
/// - **拒绝最后一条** → `result: "refused_last_conversation"` + `message`
///   （仍是 `Ok`：这是业务结果，面板要能按 `request_id` 配对并给明确提示；
///   传输出错才是 `Err`）；
/// - **落盘失败 / 工作区不存在** → `Err`（`ModuleInvokeResult.ok = false`，
///   内存与磁盘都没变）。
///
/// 不在这里发 `Error` 后端事件：通用调用通道的失败已由
/// `ModuleInvokeResult.error` 承载，再发一条会让面板同时弹 toast + 显示失败。
/// `request_id` 原样回显：`ModuleInvokeResult` 只回显 `module` / `method`，
/// 面板并发删除时只能靠它把回包配到请求上。
fn delete_conversation_entry(state: &ModuleState, payload: &Value) -> Result<Value, String> {
    let team_id = payload
        .get("team_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{DELETE_CONVERSATION} 必须指定 team_id（没有默认智能体）"))?;
    let request_id = match payload.get("request_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if id.is_empty() => None,
        Some(Value::String(id)) => Some(id.as_str()),
        Some(_) => return Err(format!("{DELETE_CONVERSATION} 的 request_id 必须是字符串")),
    };
    let workspace_id = payload
        .get("workspace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{DELETE_CONVERSATION} 缺少 workspace_id"))?;
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{DELETE_CONVERSATION} 缺少 conversation_id"))?;

    let store = state.store(team_id);
    let (result, conversation, message) =
        match store.delete_conversation_entry(workspace_id, conversation_id)? {
            ConversationEntryRemoval::Deleted(conv) => {
                let message = format!("已删除对话「{}」的入口（聊天历史保留）", conv.name);
                ("deleted", Some(conv), message)
            }
            ConversationEntryRemoval::AlreadyAbsent => (
                "already_absent",
                None,
                "该对话已不在列表中（可能已在其他窗口删除）".to_string(),
            ),
            ConversationEntryRemoval::RefusedLastConversation(conv) => {
                let message = format!(
                "「{}」是该工作区的最后一条对话，不能删除：每个工作区至少保留一条（聊天历史保留）",
                conv.name
            );
                ("refused_last_conversation", Some(conv), message)
            }
        };
    let mut out = json!({
        "team_id": team_id,
        "workspace_id": workspace_id,
        "conversation_id": conversation_id,
        "result": result,
        "conversation": conversation,
        "message": message,
    });
    if let Some(request_id) = request_id {
        out["request_id"] = json!(request_id);
    }
    Ok(out)
}

// ── 会话增删的带回执版本（模块私有写方法）────────────────────────────────

/// 解析模块私有方法必填的 `team_id`。
///
/// 与线协议命令不同：那里的 `team_id` 由 `handle` 统一归一化成 `Option`
/// （缺失时给「该命令必须指定 team_id」），这里**逐字**报出是哪条方法缺参——
/// 面板把 `ModuleInvokeResult.error` 原样显示给用户，错误里带方法名才好排查。
/// 四种「缺」形态（字段不存在 / `null` / 空串 / 非字符串）都收敛到同一条。
fn required_team_id<'a>(payload: &'a Value, method: &str) -> Result<&'a str, String> {
    payload
        .get("team_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{method} 必须指定 team_id（没有默认智能体）"))
}

/// 解析模块私有方法的可选 `request_id`（回显用）。
///
/// 非字符串**明确报错**而不是静默丢弃：调用方在等这个 id 配对，丢掉它只会让
/// 面板等到超时才说「未收到可匹配回执」，掩盖了真正的原因（载荷写错）。
fn optional_request_id<'a>(payload: &'a Value, method: &str) -> Result<Option<&'a str>, String> {
    match payload.get("request_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if id.is_empty() => Ok(None),
        Some(Value::String(id)) => Ok(Some(id.as_str())),
        Some(_) => Err(format!("{method} 的 request_id 必须是字符串")),
    }
}

/// 把 `request_id` 塞进回执（只在调用方给了的时候）。
fn with_request_id(out: &mut Value, request_id: Option<&str>) {
    if let Some(request_id) = request_id {
        out["request_id"] = json!(request_id);
    }
}

/// 新建 / 更新工作区会话（模块私有写方法 [`SAVE_SESSION_OP`]）。
///
/// 与宿主命令 [`save_session`] 的区别只在**回执**：这里把 store 返回的会话
/// 原样带回，面板因此能拿到 Core 生成的 slug id（`created` 时它必然与请求里的
/// 空 id 不同），不必再靠"列表里有没有 id === 'new' 的条目"这种不可能成立的
/// 猜法。语义本身零复制：仍然只有 [`WorkspaceStore::upsert`] 一套规则
/// （名称 trim / 目录规范化去重 / 上限 / 退役通道拒绝 / 元数据编辑保留对话）。
///
/// `result` 的判定放在 upsert **之前**（`creating`）：id 为空 = 必然新建；id
/// 非空但 store 里没有 = 也是新建（面板从 JSON 导入了一份带 id 的新档）。
/// 判定与 store 内部 `session.id.trim().is_empty()` 的生成条件一致，不会出现
/// 「说是 created，实际覆盖了别人」——upsert 成功即代表写入生效，两者不冲突。
fn save_session_op(state: &ModuleState, payload: &Value) -> Result<Value, String> {
    let team_id = required_team_id(payload, SAVE_SESSION_OP)?;
    let request_id = optional_request_id(payload, SAVE_SESSION_OP)?;
    let session: WorkspaceSessionInfo = match payload.get("session") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| format!("{SAVE_SESSION_OP} 的 session 解析失败: {e}"))?,
        None => return Err(format!("{SAVE_SESSION_OP} 缺少 session")),
    };
    let store = state.store(team_id);
    let creating = session.id.trim().is_empty() || store.get(session.id.trim()).is_none();
    let mut out = match store.upsert(session) {
        Ok(saved) => {
            let result = if creating { "created" } else { "updated" };
            let message = if creating {
                format!("已创建工作区「{}」（{}）", saved.name, saved.id)
            } else {
                format!("已保存工作区「{}」（{}）", saved.name, saved.id)
            };
            json!({
                "team_id": team_id,
                "workspace_id": saved.id,
                "result": result,
                "workspace": saved,
                "message": message,
            })
        }
        // 业务拒绝（名称为空 / 目录超限 / 拒绝复用已退役通道 / 落盘失败）是
        // **`Ok` + `result: "rejected"`**，不是 `Err`：Core 对 `Err` 统一回
        // `data: null`，那样回执里就没有 `request_id`，面板永远配不上对，只能
        // 报「未收到可匹配回执」——把用户最需要的那句原因（模块原话）丢掉。
        // 与 `DELETE_CONVERSATION` 的 `refused_last_conversation` 同一取舍。
        Err(message) => json!({
            "team_id": team_id,
            "workspace_id": Value::Null,
            "result": "rejected",
            "workspace": Value::Null,
            "message": message,
        }),
    };
    with_request_id(&mut out, request_id);
    Ok(out)
}

/// 删除工作区会话（模块私有写方法 [`DELETE_SESSION_OP`]）。
///
/// `already_absent` 是 `Ok` 而不是 `Err`：两个窗口各点一次删除时，第二个窗口
/// 该看到"已经没了"，不是一条红色失败。真正的失败（落盘 / 缺参）才是 `Err`，
/// 此时 [`WorkspaceStore::delete`] 的候选文档语义保证内存与磁盘都没变。
fn delete_session_op(state: &ModuleState, payload: &Value) -> Result<Value, String> {
    let team_id = required_team_id(payload, DELETE_SESSION_OP)?;
    let request_id = optional_request_id(payload, DELETE_SESSION_OP)?;
    let workspace_id = payload
        .get("workspace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{DELETE_SESSION_OP} 缺少 workspace_id"))?
        .to_string();
    let store = state.store(team_id);
    // 落盘失败同样是**业务结果**（`rejected`），理由见 `save_session_op`。
    let (result, message) = match store.delete(&workspace_id) {
        Ok(true) => ("deleted", format!("已删除工作区「{workspace_id}」")),
        Ok(false) => (
            "already_absent",
            format!("工作区 {workspace_id} 不存在（可能已在其他窗口删除）"),
        ),
        Err(message) => ("rejected", message),
    };
    let mut out = json!({
        "team_id": team_id,
        "workspace_id": workspace_id,
        "result": result,
        "message": message,
    });
    with_request_id(&mut out, request_id);
    Ok(out)
}

/// 变更类命令的公共骨架：取 store → 执行 → 回执。
///
/// **列表/激活广播不在这里发**：store 的变更钩子会发 `workspace.changed`，
/// 宿主据此走完「确保通道会话 + 恢复会话级 API + 发 SessionUpdated /
/// WorkspaceSessions」。模块因此不需要知道宿主的会话子系统存在。
fn mutate<F>(state: &ModuleState, team_id: Option<&str>, f: F) -> Result<Value, String>
where
    F: FnOnce(&crate::store::WorkspaceStore) -> Result<String, String>,
{
    let store = store_or_err(state, team_id)?;
    match f(&store) {
        Ok(message) => {
            state.emit_backend(json!({
                "Error": { "session_id": null, "message": message }
            }));
            Ok(Value::Null)
        }
        Err(message) => {
            state.emit_error(team_id, message.clone());
            Err(message)
        }
    }
}

fn store_or_err(
    state: &ModuleState,
    team_id: Option<&str>,
) -> Result<Arc<crate::store::WorkspaceStore>, String> {
    let Some(team_id) = team_id else {
        let message = "该命令必须指定 team_id（没有默认智能体）".to_string();
        state.emit_error(None, message.clone());
        return Err(message);
    };
    Ok(state.store(team_id))
}

// ── git 状态 ─────────────────────────────────────────────────────────────

/// 某会话各目录的 git 快照（`RequestWorkspaceGitStatus`）。
///
/// 远程目录（`node://`）走宿主注入的 [`crate::remote::RemoteWorkspaceQuery`]
/// 接缝：git 采集必须在**对端**机器上跑，网络那一半属宿主的联邦子系统。
/// 宿主没注入（单机部署 / 联邦关闭）或查询失败时，该目录降级为占位条目，
/// 同会话的本机目录照常返回——见 [`remote_git_status`]。
async fn git_status(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let store = store_or_err(state, team_id)?;
    // 历史命名：这里的 session_id 实际是**工作区 id**（`WorkspaceStore` 的键），
    // 不是对话会话 id。改名会破坏线协议，故只注记。
    let workspace_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "RequestWorkspaceGitStatus 缺少 session_id".to_string())?
        .to_string();
    let Some(session) = store.get(&workspace_id) else {
        let message = format!("工作区会话 {workspace_id} 不存在");
        state.emit_error(team_id, message.clone());
        return Err(message);
    };
    // 可选过滤：只采这些目录（面板的「刷新此目录」）。老前端 / 手写帧不带这个
    // 字段 → 全部目录。不认得的路径直接忽略（不报错）：它要的是"少采几个"，
    // 而不是"必须是这些"——为一个笔误的路径让整卡不刷新不值得。
    let only: Option<Vec<String>> = payload.get("directories").and_then(|value| {
        value.as_array().map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
    });
    let directories = select_directories(&session.directories, only.as_deref());
    let mut results: Vec<Option<WorkspaceGitInfo>> = vec![None; directories.len()];
    let mut local: Vec<(usize, String)> = Vec::new();
    let mut remote: Vec<(usize, String, String)> = Vec::new();
    for (index, dir) in directories.iter().enumerate() {
        match dir.node() {
            Some(peer) => remote.push((index, peer.to_string(), dir.path().to_string())),
            None => local.push((index, dir.path().to_string())),
        }
    }
    // 本机采集先发车（`spawn_blocking`：多次 git 子进程，几十毫秒到几秒），
    // 再 await 远程查询——两段并行，混合目录不必串行等待。
    let local_handle = if local.is_empty() {
        None
    } else {
        let paths: Vec<String> = local.iter().map(|(_, p)| p.clone()).collect();
        Some(tokio::task::spawn_blocking(move || {
            paths.iter().map(|p| collect_dir_git(p)).collect::<Vec<_>>()
        }))
    };
    // 远程目录逐个 await：典型场景只有 1-2 个；并发要引 `futures` 依赖，
    // 收益不抵多一个 crate。对端离线时每个最多等联邦侧超时（30s）。
    for (index, peer, path) in remote {
        results[index] = Some(remote_git_status(state, &peer, &path).await);
    }
    if let Some(handle) = local_handle {
        let collected = handle.await.map_err(|e| format!("git 采集失败: {e}"))?;
        for ((index, _), info) in local.into_iter().zip(collected) {
            results[index] = Some(info);
        }
    }
    let directories: Vec<WorkspaceGitInfo> = results.into_iter().flatten().collect();
    // `full` 告诉面板这次是**全量快照**还是"只刷了这几个目录"。
    //
    // 没有它时面板只能靠"按目录合并"来兜（否则单目录刷新会让其余行消失，
    // 见面板 `applyGit`），而合并的代价是**从不删条目**：用户从工作区里删掉
    // 一个目录后，那个仓库的行会永远留在卡上（2026-12 用户报障）。
    //
    // 全量的判据就是"没给过滤"——`only` 为 None 时采的是会话的全部目录，
    // 回包即真相；给了过滤时只是这几个目录的刷新，其余条目面板必须保留。
    let full = only.is_none();
    state.emit_backend(json!({
        "WorkspaceGitStatus": {
            "team_id": team_id,
            "session_id": workspace_id,
            "full": full,
            "directories": directories,
        }
    }));
    Ok(Value::Null)
}

/// 让选定目录执行 `git fetch`，然后回一份**刷新后**的 git 状态。
///
/// ## 为什么回的是同一条 `WorkspaceGitStatus`
///
/// 面板的 `applyGit` 已经按目录合并这个事件（2026-11 审计 B1 改的）。复用
/// 它意味着 fetch 之后**不需要**任何新的 reducer、也不会出现"fetch 回来了但
/// 箭头还是旧的、要再点一次刷新"。代价是这条事件对面板而言不可区分（不知道
/// 是采集来的还是 fetch 后采集来的）——这正是我们要的：`ahead`/`behind` 的
/// 语义在两种情况下完全一样。
///
/// ## 跨机目录
///
/// 对端执行 fetch 需要一条新的联邦查询类型（`QueryKind`），那是协议面改动。
/// 这一版**跳过**远程目录并在该目录的 `error` 里写明原因：静默跳过会让用户
/// 以为"fetch 过了、确实没有新提交"，而实际上根本没连。
pub async fn fetch_git(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let store = store_or_err(state, team_id)?;
    let workspace_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "FetchWorkspaceGit 缺少 session_id".to_string())?
        .to_string();
    let Some(session) = store.get(&workspace_id) else {
        let message = format!("工作区会话 {workspace_id} 不存在");
        state.emit_error(team_id, message.clone());
        return Err(message);
    };
    let only: Option<Vec<String>> = payload.get("directories").and_then(|value| {
        value.as_array().map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
    });
    let directories = select_directories(&session.directories, only.as_deref());

    // fetch 是阻塞子进程（最多 45s × N 个目录）：整段丢进 `spawn_blocking`，
    // 不占 tokio 的工作线程。逐目录串行而不是并发——它们通常指向**同一个**
    // 远端，并发 fetch 会在服务端排队，而串行至少能让第一个先回来。
    let local: Vec<String> = directories
        .iter()
        .filter(|dir| dir.node().is_none())
        .map(|dir| dir.path().to_string())
        .collect();
    let mut failures: HashMap<String, String> = HashMap::new();
    if !local.is_empty() {
        let fetched = tokio::task::spawn_blocking(move || {
            local
                .into_iter()
                .map(|path| {
                    let outcome = crate::git::fetch_dir(&path);
                    (path, outcome)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| format!("git fetch 执行失败: {e}"))?;
        for (path, outcome) in fetched {
            if !outcome.is_empty() {
                failures.insert(path, outcome);
            }
        }
    }

    // 无论 fetch 成败都重新采集一次状态：失败时用户至少能看到 `.git` 的现状，
    // 成功时 ahead/behind 立刻变成新值。
    let mut results: Vec<Option<WorkspaceGitInfo>> = vec![None; directories.len()];
    let collector: Vec<String> = directories
        .iter()
        .filter(|dir| dir.node().is_none())
        .map(|dir| dir.path().to_string())
        .collect();
    if !collector.is_empty() {
        let collected = tokio::task::spawn_blocking(move || {
            collector
                .iter()
                .map(|path| crate::git::collect_dir_git(path))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| format!("git 采集失败: {e}"))?;
        let mut iter = collected.into_iter();
        for (index, dir) in directories.iter().enumerate() {
            if dir.node().is_none() {
                results[index] = iter.next();
            }
        }
    }
    // 跨机目录**整条不发**（不是发一个失败占位）。
    //
    // 发占位会把一个本来正常的跨机目录显示成红行、并丢掉它已有的状态；而
    // 「没做 fetch」这件事对用户的意义只是"那条路上的 ahead/behind 仍是旧
    // 基准"，这句话该由**面板**说——它才知道哪些目录是 `node://`，也才能把
    // 提示收成一条 toast 而不是在每个目录上行红字。
    // fetch 失败的原因盖在采集结果上：采集成功也可能同时"没能连上远端"，
    // 而后者才是用户点这个按钮的原因。`error` 字段本来就是这么用的
    // （目录存在但不是仓库时也走它）。
    for (index, dir) in directories.iter().enumerate() {
        if let Some(reason) = failures.get(dir.path()) {
            if let Some(Some(info)) = results.get_mut(index) {
                info.error = Some(format!("git fetch 失败：{reason}"));
            }
        }
    }
    let directories: Vec<WorkspaceGitInfo> = results.into_iter().flatten().collect();
    state.emit_backend(json!({
        "WorkspaceGitStatus": {
            "team_id": team_id,
            "session_id": workspace_id,
            // **不是全量**：跨机目录整条不发（见上），所以这份快照一定是残缺的。
            // 面板若按全量替换，那些目录的行会消失——只在 fetch 之后消失尤其费解。
            "full": false,
            "directories": directories,
        }
    }));
    Ok(Value::Null)
}

/// 让选定目录执行 `git push`，然后回一份**刷新后**的 git 状态。
///
/// 与 [`fetch_git`] 对称：同样按 `directories` 过滤（缺省 = 全部目录），同样
/// 只在**本机**目录上跑（跨机目录跳过且不发快照——对端执行需要新的联邦查询
/// 类型，这一版不支持），同样用一条 `WorkspaceGitStatus` 带回新状态，面板的
/// `applyGit` 按目录合并后 `ahead` 会自然变化。
///
/// ## 推送语义
///
/// 不带参数的 `git push`：推当前分支到它自己的上游，尊重用户 git 配置里的
/// `push.default`；**绝不**自动 `--force`。没有上游 / 远端拒绝（非快进）都由
/// git 自己报错，原因收成一句写进该目录的 `error`（与 fetch 失败同一落点，
/// 卡片上的警告角标与悬停提示会显示）。
///
/// ## 耗时与并发
///
/// 逐目录串行、每个目录共用 [`crate::git::GIT_PUSH_TIMEOUT`] 硬超时；整段
/// 丢进 `spawn_blocking`，不占 tokio 工作线程。失败也照常重采一次状态——
/// 用户至少能看到本地现状，成功时 `ahead` 归零。
pub async fn git_push(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let store = store_or_err(state, team_id)?;
    let workspace_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("{GIT_PUSH} 缺少 session_id"))?
        .to_string();
    let Some(session) = store.get(&workspace_id) else {
        let message = format!("工作区会话 {workspace_id} 不存在");
        state.emit_error(team_id, message.clone());
        return Err(message);
    };
    let only: Option<Vec<String>> = payload.get("directories").and_then(|value| {
        value.as_array().map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
    });
    let directories = select_directories(&session.directories, only.as_deref());
    if directories.is_empty() {
        let message = format!("{GIT_PUSH} 没有匹配的工作区目录");
        state.emit_error(team_id, message.clone());
        return Err(message);
    }
    let local: Vec<String> = directories
        .iter()
        .filter(|dir| dir.node().is_none())
        .map(|dir| dir.path().to_string())
        .collect();
    if local.is_empty() {
        let message = format!("{GIT_PUSH} 选中的都是跨机目录（这一版不支持推送）");
        state.emit_error(team_id, message.clone());
        return Err(message);
    }

    let mut failures: HashMap<String, String> = HashMap::new();
    let pushed = tokio::task::spawn_blocking(move || {
        local
            .into_iter()
            .map(|path| {
                let outcome = crate::git::push_dir(&path);
                (path, outcome)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| format!("git push 执行失败: {e}"))?;
    for (path, outcome) in pushed {
        if !outcome.is_empty() {
            failures.insert(path, outcome);
        }
    }

    // 无论推送成败都重采一次：成功时 ahead 归零 / 远端跟踪引用已更新，失败
    // 时也能把 `.git` 的现状带回去（与 fetch_git 同一理由）。
    let mut results: Vec<Option<WorkspaceGitInfo>> = vec![None; directories.len()];
    let collector: Vec<String> = directories
        .iter()
        .filter(|dir| dir.node().is_none())
        .map(|dir| dir.path().to_string())
        .collect();
    let collected = tokio::task::spawn_blocking(move || {
        collector
            .iter()
            .map(|path| crate::git::collect_dir_git(path))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| format!("git 采集失败: {e}"))?;
    let mut iter = collected.into_iter();
    for (index, dir) in directories.iter().enumerate() {
        if dir.node().is_none() {
            results[index] = iter.next();
        }
    }
    // 失败原因盖在采集结果上（采集成功也可能"没能推到远端"，那才是用户点
    // 这个按钮要知道的事）。跨机目录整条不发，理由同 fetch_git。
    for (index, dir) in directories.iter().enumerate() {
        if let Some(reason) = failures.get(dir.path()) {
            if let Some(Some(info)) = results.get_mut(index) {
                info.error = Some(format!("git push 失败：{reason}"));
            }
        }
    }
    let directories: Vec<WorkspaceGitInfo> = results.into_iter().flatten().collect();
    state.emit_backend(json!({
        "WorkspaceGitStatus": {
            "team_id": team_id,
            "session_id": workspace_id,
            "full": false,
            "directories": directories,
        }
    }));
    Ok(Value::Null)
}
/// 按可选过滤挑出这次要采的目录。
///
/// `wanted` 为 `None` / 空 → 全部目录（老前端 / 手写帧）。给了过滤时：
/// 命中「本机绝对路径」或「`node://<peer>/<路径>` 规范写法」都算，末尾斜杠
/// 与前导斜杠的差异不算差异（面板的写法与 store 里存的可能差一个 `/`）。
/// 不认得的路径**忽略**而不是报错——它要的是"少采几个"，不是"必须是这些"。
fn select_directories(
    all: &[crate::wire::WorkspaceDirectory],
    wanted: Option<&[String]>,
) -> Vec<crate::wire::WorkspaceDirectory> {
    let Some(wanted) = wanted.filter(|items| !items.is_empty()) else {
        return all.to_vec();
    };
    all.iter()
        .filter(|dir| {
            let qualified = match dir.node() {
                Some(peer) => crate::remote::join_node_path(peer, dir.path()),
                None => dir.path().to_string(),
            };
            let path = dir.path().trim_end_matches('/');
            let bare = path.trim_start_matches('/');
            wanted.iter().any(|want| {
                let want = want.trim();
                want == qualified
                    || want.trim_end_matches('/') == path
                    || want.trim_end_matches('/').trim_start_matches('/') == bare
            })
        })
        .cloned()
        .collect()
}

/// 远程目录降级原因（宿主未注入 [`crate::remote::REMOTE_QUERY`] 时）。
const NOT_WIRED_QUERY: &str = "跨机查询未接线（宿主未注入联邦查询能力：单机部署属正常）";

/// 单个远程目录的 git 快照。
///
/// 三级降级，逐级都只影响**这一个目录**——一个有问题的对端不该让同会话的
/// 本机目录也看不到：
///
/// 1. 接缝未注入 → 占位（单机部署的常态，与改造前文案一致）；
/// 2. 查询失败（对端离线 / 未授权 / 沙箱拒绝 / 超时）→ 占位 + 对端给的原因；
/// 3. 载荷解析失败（对端版本不匹配）→ 占位 + 解析错误。
async fn remote_git_status(state: &ModuleState, peer: &str, path: &str) -> WorkspaceGitInfo {
    let qualified = crate::remote::join_node_path(peer, path);
    let Some(query) = state.remote_query() else {
        return remote_git_placeholder(&qualified, NOT_WIRED_QUERY.to_string());
    };
    match query.git_status(peer.to_string(), path.to_string()).await {
        Ok(payload) => decode_remote_git(&payload, &qualified),
        Err(message) => remote_git_placeholder(&qualified, message),
    }
}

/// 解析对端回推的 `{"git": WorkspaceGitInfo}`，并把目录名换成本机视角的
/// 规范写法。
///
/// `directory` 必须改写：对端回的是**它本机**的绝对路径（`/srv/repo`），
/// 原样透传会让面板把它当本机目录（`panel-ui/workspace.ts` 的 `directoryNode`
/// 只认 `node://` 前缀），git 卡片于是归错组。
fn decode_remote_git(payload: &Value, qualified: &str) -> WorkspaceGitInfo {
    let raw = payload.get("git").cloned().unwrap_or(Value::Null);
    match serde_json::from_value::<WorkspaceGitInfo>(raw) {
        Ok(mut info) => {
            info.directory = qualified.to_string();
            info
        }
        Err(error) => remote_git_placeholder(
            qualified,
            format!("对端返回的 git 载荷无法解析（对端版本可能较旧）: {error}"),
        ),
    }
}

/// 远程 git 状态占位（对端不可采集）：保留 `node://` 标注与原因。
fn remote_git_placeholder(qualified_directory: &str, message: String) -> WorkspaceGitInfo {
    WorkspaceGitInfo {
        directory: qualified_directory.to_string(),
        is_repo: false,
        error: Some(message),
        ..Default::default()
    }
}

// ── 提交图（模块私有读方法） ──────────────────────────────────────────────

/// 某目录的提交图（[`GIT_GRAPH`]，面板「Git 图」视图）。
///
/// ## 目录必须是本会话声明的那些
///
/// 面板发过来的 `directory` 不直接拿来跑 `git`：工作区会话是"用户声明的目录
/// 集合"，让面板用任意字符串指定路径等于把模块变成一个能对文件系统任意目录
/// 执行 `git log` 的接口——跨机目录还会被误当成相对路径。所以先按
/// [`WorkspaceDirectory::path`] 比对（末尾斜杠归一），不在集合里就拒绝。
///
/// ## 失败为什么回 `Ok` + `error` 字段
///
/// `ModuleInvokeResult` 的错误回执**不带** `request_id`（协议只回显 module /
/// method），面板那边就只能等到超时才收尾。而这张视图的失败大多是**目录级**
/// 的（不是仓库 / 仓库空 / 跨机不支持 / 会话刚被删掉），完全可以带 id 回去：
/// 面板立刻显示原因，不必空转 12 秒。真正的传输/内部错误仍走 `Err`。
async fn git_graph(state: &ModuleState, payload: &Value) -> Result<Value, String> {
    let team_id = payload
        .get("team_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{GIT_GRAPH} 必须指定 team_id（没有默认智能体）"))?;
    let request_id = match payload.get("request_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if id.is_empty() => None,
        Some(Value::String(id)) => Some(id.as_str()),
        Some(_) => return Err(format!("{GIT_GRAPH} 的 request_id 必须是字符串")),
    };
    let workspace_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("{GIT_GRAPH} 缺少 session_id"))?;
    let directory = payload
        .get("directory")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| format!("{GIT_GRAPH} 缺少 directory"))?;
    // `limit` 缺省 = 一屏多一点；上限由 `collect_dir_graph` 再夹一次（两道
    // 夹取不是冗余：面板可以传任意数字，这里挡住 u64 → usize 的溢出）。
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.min(crate::git::GRAPH_COMMITS_CAP as u64) as usize)
        .unwrap_or(crate::git::GRAPH_COMMITS_DEFAULT);
    let skip = payload
        .get("skip")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(0);

    let store = state.store(team_id);
    let Some(session) = store.get(workspace_id) else {
        return Ok(graph_reply(
            directory,
            request_id,
            format!("工作区会话 {workspace_id} 不存在"),
        ));
    };
    let requested = directory.trim_end_matches('/');
    let Some(entry) = session
        .directories
        .iter()
        .find(|candidate| candidate.path().trim_end_matches('/') == requested)
    else {
        return Ok(graph_reply(
            directory,
            request_id,
            "该目录不属于这个工作区会话".to_string(),
        ));
    };
    if entry.is_remote() {
        // 对端采集需要联邦查询里新增一种类型（`QueryKind`），那是宿主协议面
        // 的改动。这一版明确拒绝而不是静默回空图——用户会以为仓库真的没提交。
        return Ok(graph_reply(
            directory,
            request_id,
            "跨机目录暂不支持提交图".to_string(),
        ));
    }
    let path = entry.path().to_string();
    // `spawn_blocking`：`git log` 是同步子进程（最长 10s），不能在 async 任务
    // 里跑——那会占住一个 runtime 线程，同时点两三个目录就能把事件循环拖慢。
    let graph =
        tokio::task::spawn_blocking(move || crate::git::collect_dir_graph(&path, limit, skip))
            .await
            .map_err(|error| format!("提交图采集失败: {error}"))?;
    let mut out =
        serde_json::to_value(&graph).map_err(|error| format!("提交图序列化失败: {error}"))?;
    if let Some(request_id) = request_id {
        out["request_id"] = json!(request_id);
    }
    Ok(out)
}

/// 目录级的失败回执：形状与成功时一致（面板只有一套解析），`error` 里给原因。
fn graph_reply(directory: &str, request_id: Option<&str>, message: String) -> Value {
    let graph = WorkspaceGitGraph {
        directory: directory.to_string(),
        error: Some(message),
        ..Default::default()
    };
    let mut out = match serde_json::to_value(&graph) {
        Ok(value) => value,
        Err(_) => json!({ "directory": directory, "is_repo": false }),
    };
    if let Some(request_id) = request_id {
        out["request_id"] = json!(request_id);
    }
    out
}

// ── 文件浏览 ─────────────────────────────────────────────────────────────

/// 列某工作区目录下的文件（`RequestWorkspaceFiles`）。
async fn files_list(
    state: &ModuleState,
    team_id: Option<&str>,
    payload: &Value,
) -> Result<Value, String> {
    let store = store_or_err(state, team_id)?;
    let workspace_id = payload
        .get("session_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "RequestWorkspaceFiles 缺少 session_id".to_string())?
        .to_string();
    let path = payload
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "RequestWorkspaceFiles 缺少 path".to_string())?
        .to_string();
    let Some(session) = store.get(&workspace_id) else {
        let message = format!("工作区会话 {workspace_id} 不存在");
        state.emit_error(team_id, message.clone());
        return Err(message);
    };
    // 跨机目录：走宿主注入的联邦查询接缝；未接线 / 失败都给明确的空结果
    // + 原因（面板显示为错误条，而不是永不返回的转圈）。
    if path.starts_with("node://") {
        let (entries, error) = match crate::remote::split_node_path(&path) {
            None => (
                Vec::new(),
                Some("远程路径格式不合法（应为 node://<节点>/<绝对路径>）".to_string()),
            ),
            Some((peer, remote_path)) => remote_files(state, &peer, &remote_path).await,
        };
        state.emit_backend(json!({
            "WorkspaceFiles": {
                "team_id": team_id,
                "session_id": workspace_id,
                "path": path,
                "entries": entries,
                "error": error,
            }
        }));
        return Ok(Value::Null);
    }
    let directories = session.directories.clone();
    let requested = path.clone();
    let collected = tokio::task::spawn_blocking(move || {
        let resolved = files::resolve_within_directories(&directories, &requested)?;
        files::collect_dir_files(&resolved)
    })
    .await;
    let (entries, error) = match collected {
        Ok(Ok(entries)) => (entries, None),
        Ok(Err(message)) => (Vec::new(), Some(message)),
        Err(error) => (Vec::new(), Some(format!("目录读取失败: {error}"))),
    };
    state.emit_backend(json!({
        "WorkspaceFiles": {
            "team_id": team_id,
            "session_id": workspace_id,
            "path": path,
            "entries": entries,
            "error": error,
        }
    }));
    Ok(Value::Null)
}

/// 目录选择器浏览（`RequestBrowseDirectories`）。
async fn browse(state: &ModuleState, payload: &Value) -> Result<Value, String> {
    let path = payload
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // 远程路径：走联邦查询接缝；未接线 / 失败都给空结果 + 原因。
    if let Some(raw) = path.as_deref() {
        if raw.starts_with("node://") {
            let (roots, entries, error) = match crate::remote::split_node_path(raw) {
                None => (
                    Vec::new(),
                    Vec::new(),
                    Some("远程路径格式不合法（应为 node://<节点>/<绝对路径>）".to_string()),
                ),
                Some((peer, remote_path)) => remote_browse(state, &peer, &remote_path).await,
            };
            state.emit_backend(json!({
                "BrowseDirectories": {
                    "path": raw,
                    "roots": roots,
                    "entries": entries,
                    "error": error,
                }
            }));
            return Ok(Value::Null);
        }
    }
    // 浏览根 = **全部已加载 persona** 的工作区目录并集 ∪ HOME。
    // 模块自己拥有所有 store，所以这件事不再需要宿主代劳。
    let roots = browse_roots(state);
    match path {
        None => {
            state.emit_backend(json!({
                "BrowseDirectories": {
                    "path": null,
                    "roots": roots,
                    "entries": Vec::<WorkspaceFileEntry>::new(),
                    "error": null,
                }
            }));
        }
        Some(requested) => {
            let wanted = requested.clone();
            let roots_for_task = roots.clone();
            let collected = tokio::task::spawn_blocking(move || {
                let resolved = files::resolve_within_browse_roots(&roots_for_task, &wanted)?;
                files::collect_child_dirs(&resolved)
            })
            .await;
            let (entries, error) = match collected {
                Ok(Ok(entries)) => (entries, None),
                Ok(Err(message)) => (Vec::new(), Some(message)),
                Err(error) => (Vec::new(), Some(format!("目录浏览失败: {error}"))),
            };
            state.emit_backend(json!({
                "BrowseDirectories": {
                    "path": requested,
                    "roots": Vec::<BrowseRoot>::new(),
                    "entries": entries,
                    "error": error,
                }
            }));
        }
    }
    Ok(Value::Null)
}

/// 把对端回的路径（对端本机绝对路径）改写成 `node://<peer>/<path>`。
///
/// 对端只知道自己那台机器的路径（`/srv/repo`）。原样透传会让面板把后续
/// 「进入这个目录」的请求当成**本机**路径发出去——本机恰好有同名目录就静默
/// 串台（用户以为在看对端，其实在看自己），否则报「路径不在浏览根内」。
/// git 那条链路早就在做同一件事（`decode_remote_git` 把 `directory` 换成
/// qualified 写法），文件清单与目录浏览这两条此前漏了（2026-11）。
///
/// 已经带 `node://` 前缀的保持原样：联邦只有一层，理论上不会出现，但真出现
/// 时再叠一层会拼出 `node://a/node://b/...` 这种没人能解析的串。
fn qualify_remote_path(peer: &str, path: &str) -> String {
    if path.starts_with("node://") {
        return path.to_string();
    }
    crate::remote::join_node_path(peer, path)
}

/// 远程目录的文件清单（`(entries, error)`，两者互斥地表达成功与失败）。
///
/// 错误**不外抛**：`WorkspaceFiles` 事件里的 `error` 字段是面板错误条的
/// 唯一来源，抛出去会让前端一直转圈。
async fn remote_files(
    state: &ModuleState,
    peer: &str,
    path: &str,
) -> (Vec<WorkspaceFileEntry>, Option<String>) {
    let Some(query) = state.remote_query() else {
        return (Vec::new(), Some(NOT_WIRED_QUERY.to_string()));
    };
    match query.list_files(peer.to_string(), path.to_string()).await {
        Ok(payload) => {
            let raw = payload.get("entries").cloned().unwrap_or(Value::Null);
            match serde_json::from_value::<Vec<WorkspaceFileEntry>>(raw) {
                Ok(mut entries) => {
                    // 面板拿 `entry.path` 直接当下一层请求的 path（文件浏览器
                    // 的展开键也是它），必须回写成跨机写法。
                    for entry in &mut entries {
                        entry.path = qualify_remote_path(peer, &entry.path);
                    }
                    (entries, None)
                }
                Err(error) => (
                    Vec::new(),
                    Some(format!(
                        "对端返回的文件清单无法解析（对端版本可能较旧）: {error}"
                    )),
                ),
            }
        }
        Err(message) => (Vec::new(), Some(message)),
    }
}

/// 远程目录浏览（`(roots, entries, error)`）。
///
/// 根列表请求由模块侧先解析：`node://<peer>/` 剥完前缀是 `"/"`，对端把
/// `"/"` 与空串都当"列根"，所以这里不做额外归一化——两端口径一致，
/// 多一层本地特判只会在对端换实现时对不上。
///
/// 回包里的 `roots[].path` / `entries[].path` 一律改写成 `node://<peer>/…`
/// （见 [`qualify_remote_path`]）：面板把它们原样作为下一次浏览/选择的值，
/// 少了这一步就等于「点进对端目录 → 变成浏览本机同名路径」。
async fn remote_browse(
    state: &ModuleState,
    peer: &str,
    path: &str,
) -> (Vec<BrowseRoot>, Vec<WorkspaceFileEntry>, Option<String>) {
    let Some(query) = state.remote_query() else {
        return (Vec::new(), Vec::new(), Some(NOT_WIRED_QUERY.to_string()));
    };
    match query.browse(peer.to_string(), path.to_string()).await {
        Ok(payload) => {
            let roots = payload
                .get("roots")
                .cloned()
                .map(serde_json::from_value::<Vec<BrowseRoot>>)
                .transpose();
            let entries = payload
                .get("entries")
                .cloned()
                .map(serde_json::from_value::<Vec<WorkspaceFileEntry>>)
                .transpose();
            match (roots, entries) {
                (Ok(roots), Ok(entries)) => {
                    let mut roots = roots.unwrap_or_default();
                    let mut entries = entries.unwrap_or_default();
                    for root in &mut roots {
                        root.path = qualify_remote_path(peer, &root.path);
                    }
                    for entry in &mut entries {
                        entry.path = qualify_remote_path(peer, &entry.path);
                    }
                    (roots, entries, None)
                }
                (Err(error), _) | (_, Err(error)) => (
                    Vec::new(),
                    Vec::new(),
                    Some(format!(
                        "对端返回的目录浏览结果无法解析（对端版本可能较旧）: {error}"
                    )),
                ),
            }
        }
        Err(message) => (Vec::new(), Vec::new(), Some(message)),
    }
}

/// 目录选择器的浏览根：HOME + 全部已加载 persona 的工作区目录（去重）。
fn browse_roots(state: &ModuleState) -> Vec<BrowseRoot> {
    let mut directories: Vec<WorkspaceDirectory> = Vec::new();
    let mut labels: HashMap<String, String> = HashMap::new();
    for store in state.all_stores() {
        let (sessions, _) = store.snapshot();
        for session in sessions {
            for dir in session.directories {
                if !labels.contains_key(dir.path()) {
                    labels.insert(dir.path().to_string(), session.name.clone());
                }
                directories.push(dir);
            }
        }
    }
    files::browse_roots(&directories, &labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    fn state_with(dir: &std::path::Path) -> Arc<ModuleState> {
        let state = Arc::new(ModuleState::new(Config {
            state_dir: dir.to_string_lossy().into_owned(),
        }));
        state.attach_self();
        state
    }

    /// 认领语义：无关命令返回 `None`（不抢别人的命令域）。
    #[tokio::test]
    async fn unknown_command_is_not_claimed() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-claim-{}", std::process::id()));
        let state = state_with(&dir);
        assert!(handle(&state, "RequestState", json!({})).await.is_none());
        assert!(handle(&state, "SendMessage", json!({"team_id": "t"}))
            .await
            .is_none());
        assert!(
            handle(&state, "RequestWorkspaceSessions", json!({"team_id": "t"}))
                .await
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缺 team_id → 明确报错（没有默认人格兜底）。
    #[tokio::test]
    async fn missing_team_id_is_an_error() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-team-{}", std::process::id()));
        let state = state_with(&dir);
        let outcome = handle(&state, "RequestWorkspaceSessions", json!({}))
            .await
            .expect("claimed");
        assert!(outcome.unwrap_err().contains("team_id"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 保存 → 请求列表：事件里带 sessions 与 active。
    #[tokio::test]
    async fn save_then_list_emits_sessions_event() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = state_with(&dir);
        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let seen = seen.clone();
            state.set_event_sink(Arc::new(move |event| {
                if event.name == crate::events::BACKEND_EVENT {
                    seen.lock().unwrap().push(event.payload);
                }
            }));
        }
        let saved = handle(
            &state,
            "SaveWorkspaceSession",
            json!({
                "team_id": "t",
                "session": {"name": "Proj", "directories": ["/srv/a"]}
            }),
        )
        .await
        .expect("claimed");
        assert!(saved.is_ok(), "{saved:?}");
        handle(&state, "RequestWorkspaceSessions", json!({"team_id": "t"}))
            .await
            .expect("claimed")
            .expect("ok");
        let events = seen.lock().unwrap().clone();
        let sessions = events
            .iter()
            .find_map(|value| value.get("WorkspaceSessions"))
            .expect("应有 WorkspaceSessions 事件");
        assert_eq!(sessions["sessions"][0]["id"], "proj");
        assert!(sessions["active"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// git 状态：不存在的会话 → 错误（而不是空结果）。
    #[tokio::test]
    async fn git_status_rejects_unknown_workspace() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-git-{}", std::process::id()));
        let state = state_with(&dir);
        let outcome = handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "ghost"}),
        )
        .await
        .expect("claimed");
        assert!(outcome.unwrap_err().contains("不存在"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 跨机查询接缝（`node://` 目录）──────────────────────────────────

    /// 假的跨机查询：记录收到的 `(peer, path)`，按预设回包或报错。
    ///
    /// 用真的 trait 而不是桩函数：这样"模块确实按服务键取到了句柄、并按
    /// 语义方法调用"这件事被端到端覆盖，而不只是测到我们自己的分支。
    struct FakeQuery {
        git: Result<Value, String>,
        files: Result<Value, String>,
        browse: Result<Value, String>,
        calls: Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
    }

    impl FakeQuery {
        fn new(git: Result<Value, String>) -> Self {
            Self {
                git,
                files: Ok(json!({"entries": []})),
                browse: Ok(json!({"roots": [], "entries": []})),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn record(&self, kind: &str, peer: &str, path: &str) {
            self.calls
                .lock()
                .unwrap()
                .push((kind.to_string(), peer.to_string(), path.to_string()));
        }
    }

    impl crate::remote::RemoteWorkspaceQuery for FakeQuery {
        fn git_status(&self, peer: String, path: String) -> crate::remote::QueryFuture {
            self.record("git", &peer, &path);
            let result = self.git.clone();
            Box::pin(async move { result })
        }

        fn list_files(&self, peer: String, path: String) -> crate::remote::QueryFuture {
            self.record("files", &peer, &path);
            let result = self.files.clone();
            Box::pin(async move { result })
        }

        fn browse(&self, peer: String, path: String) -> crate::remote::QueryFuture {
            self.record("browse", &peer, &path);
            let result = self.browse.clone();
            Box::pin(async move { result })
        }
    }

    /// 建一个含远程目录的会话，并把事件出口接上。
    async fn state_with_remote_dir(
        dir: &std::path::Path,
        directories: Value,
    ) -> (Arc<ModuleState>, Arc<std::sync::Mutex<Vec<Value>>>) {
        let _ = std::fs::remove_dir_all(dir);
        let state = state_with(dir);
        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let seen = seen.clone();
            state.set_event_sink(Arc::new(move |event| {
                if event.name == crate::events::BACKEND_EVENT {
                    seen.lock().unwrap().push(event.payload);
                }
            }));
        }
        handle(
            &state,
            "SaveWorkspaceSession",
            json!({
                "team_id": "t",
                "session": {"id": "s", "name": "s", "directories": directories},
            }),
        )
        .await
        .expect("claimed")
        .expect("saved");
        (state, seen)
    }

    /// 注入接缝后，远程目录真的去问了宿主，且 `directory` 被换回
    /// `node://` 规范形状（否则面板按本机目录归组）。
    #[tokio::test]
    async fn remote_git_status_uses_injected_query() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-rgit-{}", std::process::id()));
        let fake = Arc::new(FakeQuery::new(Ok(json!({
            "git": {
                "directory": "/srv/repo",
                "is_repo": true,
                "branch": "main",
                "modified": 3,
            }
        }))));
        let (state, seen) = state_with_remote_dir(&dir, json!(["node://gpu-box/srv/repo"])).await;
        state.set_remote_query(Some(fake.clone()));

        handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "s"}),
        )
        .await
        .expect("claimed")
        .expect("ok");

        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![("git".into(), "gpu-box".into(), "/srv/repo".into())],
            "应按语义方法问到对端绝对路径"
        );
        let status = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceGitStatus").cloned())
            .expect("应有 WorkspaceGitStatus 事件");
        let git = &status["directories"][0];
        assert_eq!(git["directory"], "node://gpu-box/srv/repo");
        assert_eq!(git["is_repo"], true);
        assert_eq!(git["branch"], "main");
        assert!(git["error"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 对端报错 → 只该目录降级成占位（带对端原因），不抛错、不拖累别的目录。
    #[tokio::test]
    async fn remote_git_status_failure_degrades_to_placeholder() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-rgitf-{}", std::process::id()));
        let fake = Arc::new(FakeQuery::new(Err(
            "远程节点「gpu-box」不在线或不存在（跨机工作区查询）".to_string(),
        )));
        let (state, seen) = state_with_remote_dir(&dir, json!(["node://gpu-box/srv/repo"])).await;
        state.set_remote_query(Some(fake));

        handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "s"}),
        )
        .await
        .expect("claimed")
        .expect("远程失败不该让整条命令失败");

        let status = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceGitStatus").cloned())
            .expect("应有 WorkspaceGitStatus 事件");
        let git = &status["directories"][0];
        assert_eq!(git["directory"], "node://gpu-box/srv/repo");
        assert_eq!(git["is_repo"], false);
        assert!(
            git["error"].as_str().unwrap_or_default().contains("不在线"),
            "错误文案应透传对端原因: {git:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未注入接缝（单机部署）→ 占位，文案说明是"未接线"。
    #[tokio::test]
    async fn remote_git_status_without_seam_is_placeholder() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-rgitn-{}", std::process::id()));
        let (state, seen) = state_with_remote_dir(&dir, json!(["node://gpu-box/srv/repo"])).await;
        handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "s"}),
        )
        .await
        .expect("claimed")
        .expect("ok");
        let status = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceGitStatus").cloned())
            .expect("应有 WorkspaceGitStatus 事件");
        let git = &status["directories"][0];
        assert_eq!(git["is_repo"], false);
        assert!(git["error"].as_str().unwrap_or_default().contains("未接线"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// git 子进程）。不认得的路径忽略，不报错。
    #[tokio::test]
    async fn git_status_directory_filter_limits_collection() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-gitf-{}", std::process::id()));
        let (state, seen) = state_with_remote_dir(
            &dir,
            json!(["node://gpu-box/srv/a", "node://gpu-box/srv/b"]),
        )
        .await;
        let fake = Arc::new(FakeQuery::new(Ok(
            json!({"git": {"directory": "/srv/a", "is_repo": true}}),
        )));
        state.set_remote_query(Some(fake.clone()));

        handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "s", "directories": ["node://gpu-box/srv/b"]}),
        )
        .await
        .expect("claimed")
        .expect("ok");

        // 只问了对端 b，没问 a——这才是"单目录刷新"的意义。
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].2, "/srv/b");
        let status = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceGitStatus").cloned())
            .expect("应有 WorkspaceGitStatus 事件");
        assert_eq!(status["directories"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            status["full"], false,
            "带过滤 = 只是这几个目录的刷新，面板必须保留其余条目"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不带过滤 = **全量快照**（`full: true`）。
    ///
    /// 面板据此整份替换本地快照——否则"从工作区删掉一个目录"之后，那个仓库
    /// 的行会永远留在 git 卡上（合并语义从不删条目，2026-12 用户报障）。
    #[tokio::test]
    async fn git_status_without_filter_is_a_full_snapshot() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-gitfull-{}", std::process::id()));
        let (state, seen) = state_with_remote_dir(
            &dir,
            json!(["node://gpu-box/srv/a", "node://gpu-box/srv/b"]),
        )
        .await;
        let fake = Arc::new(FakeQuery::new(Ok(
            json!({"git": {"directory": "/srv/a", "is_repo": true}}),
        )));
        state.set_remote_query(Some(fake.clone()));

        handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "s"}),
        )
        .await
        .expect("claimed")
        .expect("ok");

        assert_eq!(fake.calls.lock().unwrap().len(), 2, "不带过滤要采全部目录");
        let status = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceGitStatus").cloned())
            .expect("应有 WorkspaceGitStatus 事件");
        assert_eq!(status["full"], true, "不带过滤 = 全量快照");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 过滤里写了不存在的路径：忽略它，其余照旧（不能因为一个笔误整卡不刷新）。
    #[tokio::test]
    async fn git_status_unknown_filtered_directory_is_ignored() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-gitfu-{}", std::process::id()));
        let (state, seen) = state_with_remote_dir(&dir, json!(["node://gpu-box/srv/a"])).await;
        let fake = Arc::new(FakeQuery::new(Ok(
            json!({"git": {"directory": "/srv/a", "is_repo": true}}),
        )));
        state.set_remote_query(Some(fake.clone()));

        handle(
            &state,
            "RequestWorkspaceGitStatus",
            json!({"team_id": "t", "session_id": "s", "directories": ["/nope/elsewhere"]}),
        )
        .await
        .expect("claimed")
        .expect("ok");

        assert!(
            fake.calls.lock().unwrap().is_empty(),
            "笔误路径不该触发采集"
        );
        let status = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceGitStatus").cloned())
            .expect("应有 WorkspaceGitStatus 事件");
        assert_eq!(status["directories"].as_array().map(Vec::len), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `select_directories` 的匹配口径：本机路径 / `node://` 写法都认，尾斜杠
    /// 与首斜杠的差异不算差异；缺省与空表都是"全部"。
    #[test]
    fn select_directories_matches_both_path_forms() {
        use crate::wire::WorkspaceDirectory;
        let all = vec![
            WorkspaceDirectory::local("/srv/repo"),
            WorkspaceDirectory::Qualified {
                path: "/root/remote".into(),
                node: Some("gpu".into()),
            },
        ];
        // 缺省 / 空 → 全部
        assert_eq!(select_directories(&all, None).len(), 2);
        assert_eq!(select_directories(&all, Some(&[])).len(), 2);
        // 本机路径（带不带末尾斜杠都命中）
        assert_eq!(
            select_directories(&all, Some(&["/srv/repo/".to_string()]))
                .iter()
                .map(|d| d.path().to_string())
                .collect::<Vec<_>>(),
            vec!["/srv/repo".to_string()]
        );
        // 跨机目录用 `node://<peer>/<路径>` 规范写法
        assert_eq!(
            select_directories(&all, Some(&["node://gpu/root/remote".to_string()]))
                .iter()
                .map(|d| d.path().to_string())
                .collect::<Vec<_>>(),
            vec!["/root/remote".to_string()]
        );
        // 不认得的忽略
        assert!(select_directories(&all, Some(&["/nope".to_string()])).is_empty());
    }

    /// 文件浏览：远程路径走接缝（面板要的是空结果 + error，不是抛错）。
    #[tokio::test]
    async fn remote_files_use_injected_query() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-rfiles-{}", std::process::id()));
        let fake = Arc::new(FakeQuery {
            git: Ok(json!({})),
            files: Ok(json!({"entries": [
                {"name": "Cargo.toml", "path": "/srv/repo/Cargo.toml", "is_dir": false, "size": 42}
            ]})),
            browse: Ok(json!({"roots": [], "entries": []})),
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let (state, seen) = state_with_remote_dir(&dir, json!(["node://gpu-box/srv/repo"])).await;
        state.set_remote_query(Some(fake.clone()));

        handle(
            &state,
            "RequestWorkspaceFiles",
            json!({"team_id": "t", "session_id": "s", "path": "node://gpu-box/srv/repo"}),
        )
        .await
        .expect("claimed")
        .expect("ok");

        assert_eq!(
            fake.calls.lock().unwrap().clone(),
            vec![("files".into(), "gpu-box".into(), "/srv/repo".into())]
        );
        let event = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("WorkspaceFiles").cloned())
            .expect("应有 WorkspaceFiles 事件");
        assert_eq!(event["entries"][0]["name"], "Cargo.toml");
        // 路径回写成跨机写法：面板拿 entry.path 当下一层请求的 path，
        // 原样回对端本机路径会让「展开子目录」变成浏览本机同名路径。
        assert_eq!(
            event["entries"][0]["path"],
            "node://gpu-box/srv/repo/Cargo.toml"
        );
        assert!(event["error"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目录浏览：根列表请求（`node://peer/`）剥成对端 `"/"`。
    #[tokio::test]
    async fn remote_browse_uses_injected_query() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-rbrowse-{}", std::process::id()));
        let fake = Arc::new(FakeQuery {
            git: Ok(json!({})),
            files: Ok(json!({"entries": []})),
            browse: Ok(json!({
                "roots": [{"label": "gpu-box", "path": "/srv"}],
                "entries": [],
            })),
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let (state, seen) = state_with_remote_dir(&dir, json!(["node://gpu-box/srv/repo"])).await;
        state.set_remote_query(Some(fake.clone()));

        handle(
            &state,
            "RequestBrowseDirectories",
            json!({"team_id": "t", "path": "node://gpu-box/"}),
        )
        .await
        .expect("claimed")
        .expect("ok");

        assert_eq!(
            fake.calls.lock().unwrap().clone(),
            vec![("browse".into(), "gpu-box".into(), "/".into())],
            "`node://peer/` 应剥成对端根目录"
        );
        let event = seen
            .lock()
            .unwrap()
            .iter()
            .find_map(|value| value.get("BrowseDirectories").cloned())
            .expect("应有 BrowseDirectories 事件");
        assert_eq!(
            event["roots"][0]["path"], "node://gpu-box/srv",
            "对端回的是它自己的本机路径，必须改写成跨机写法，\
             否则面板点进去就变成浏览本机同名目录（2026-11 联邦浏览故障）"
        );
        assert!(event["error"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 浏览根：没有会话时只有家目录。
    #[tokio::test]
    async fn browse_roots_without_sessions_are_home_only() {
        let dir = std::env::temp_dir().join(format!("echo-ws-cmd-roots-{}", std::process::id()));
        let state = state_with(&dir);
        let roots = browse_roots(&state);
        assert!(roots.iter().all(|root| std::env::var("HOME")
            .map(|home| root.path == home || !root.path.is_empty())
            .unwrap_or(true)));
        assert!(roots.len() <= 1, "roots: {roots:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod command_name_tests {
    use super::*;

    /// 具名常量与 `COMMANDS` 数组必须一致。
    ///
    /// 宿主按 `COMMANDS` 判断"这条命令归我处理"，同时按具名常量分发；两边分叉
    /// 的表现是「命令被本模块认领了，但分发时走不到对应分支」——静默无操作。
    #[test]
    fn named_constants_match_the_commands_array() {
        let expected = [
            REQUEST_SESSIONS,
            SAVE_SESSION,
            DELETE_SESSION,
            ACTIVATE_SESSION,
            REQUEST_GIT_STATUS,
            FETCH_GIT,
            REQUEST_FILES,
            REQUEST_BROWSE_DIRECTORIES,
            SET_CONVERSATION_API_PROFILE,
            RENAME_API_PROFILE,
            OVERVIEW,
            DELETE_CONVERSATION,
            GIT_GRAPH,
            GIT_PUSH,
            SAVE_SESSION_OP,
            DELETE_SESSION_OP,
        ];
        assert_eq!(COMMANDS, expected);
    }
}
