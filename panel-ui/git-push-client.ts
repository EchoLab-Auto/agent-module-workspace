//! `workspace.gitPush` 的面板 helper（2026-12）。
//!
//! 推送是模块私有写方法，走通用调用通道（与 `workspace.gitGraph` 同一条）：
//!
//! ```jsonc
//! {"InvokeModuleOp":{"module":"echo-agent.workspace","method":"workspace.gitPush",
//!   "payload":{"team_id":"t","session_id":"<工作区 id>",
//!              "directories":["/abs/repo"],"request_id":"p-1"}}}
//! ```
//!
//! 完成 **不靠回执配对**：模块推完会发一条 `WorkspaceGitStatus`（与
//! `FetchWorkspaceGit` 同一形状），卡片的 `applyGit` 按目录合并时推进
//! `gitDirRevision`，组件据此收掉忙碌态并把 `ahead` 归零。失败原因写在该
//! 目录快照的 `error` 里（面板的警告角标显示）。
//!
//! 那为什么还要 `request_id`：`ModuleInvokeResult` 失败时没有 `data`，回执
//! 只能按 module/method 认——本扩展的 `acceptEvent` 用它把这条私有方法的
//! 回执拦下来（不进入壳的通用 reducer）。成功/失败都认，不参与状态配对。

import { sendCommand } from '@echo-agent/panel';

/** 工作区模块 id（与 Rust `MODULE_ID` 同值）。 */
export const MODULE_ID = 'echo-agent.workspace';
/** 模块私有方法名（与 Rust `commands::GIT_PUSH` 同值）。 */
export const GIT_PUSH_METHOD = 'workspace.gitPush';

let counter = 0;

export interface GitPushRequest {
  teamId: string | null;
  /** **工作区 id**（不是对话会话 id；调用方负责解析）。 */
  sessionId: string;
  /** 要推送的目录（只传本机、有上游且领先的仓库）。 */
  directories: string[];
}

/** 发一次推送请求；返回 false = 没发出去（调用方应立即收掉忙碌态）。 */
export function sendGitPush(input: GitPushRequest): boolean {
  if (!input.teamId || !input.sessionId || !input.directories.length) return false;
  counter += 1;
  return sendCommand({
    InvokeModuleOp: {
      module: MODULE_ID,
      method: GIT_PUSH_METHOD,
      payload: {
        team_id: input.teamId,
        session_id: input.sessionId,
        directories: input.directories,
        request_id: `push-${counter}`,
      },
    },
  });
}

/**
 * 消费一条事件：`workspace.gitPush` 的 `ModuleInvokeResult` 返回 true（本扩展
 * 已消化，不进壳的通用 reducer），其余返回 false。
 */
export function consumeGitPushResult(event: unknown): boolean {
  const result = (
    event as { ModuleInvokeResult?: { module?: unknown; method?: unknown } } | null
  )?.ModuleInvokeResult;
  return result?.module === MODULE_ID && result?.method === GIT_PUSH_METHOD;
}
