//! 工作区会话增删的**带回执**写通道（2026-12）。
//!
//! ## 为什么需要它
//!
//! 面板原先直接发宿主命令 `SaveWorkspaceSession` / `DeleteWorkspaceSession`：
//! 那两条回 `Value::Null`，面板**永远拿不到"成没成"**，于是只能靠列表广播猜。
//! 两处猜法都是错的：
//!
//! 1. 新建把动作记成 `save:new`，再找列表里 `id === 'new'` 的条目 —— 而 Core
//!    新建时 id 由 `slugify(name)` 生成，这个条件**永远不成立**：工作区建成了、
//!    卡片也出现了，8 秒后照样弹「操作超时」，用户以为失败了就再点一次，于是
//!    多出 `xxx-2`；
//! 2. 编辑的完成判定是「列表里有没有这个 id」——它本来就在，于是**任何**一次
//!    无关广播（别的窗口改了别的工作区、点刷新、重连重拉）都会被当成保存成功。
//!
//! 现在改走模块私有写方法（同一条通用调用通道 `InvokeModuleOp`，宿主只搬运）：
//!
//! ```text
//! {"InvokeModuleOp":{"module":"echo-agent.workspace",
//!                    "method":"workspace.saveSession",
//!                    "payload":{"team_id":"t","session":{…},"request_id":"…"}}}
//! {"InvokeModuleOp":{"module":"echo-agent.workspace",
//!                    "method":"workspace.deleteSession",
//!                    "payload":{"team_id":"t","workspace_id":"proj","request_id":"…"}}}
//! ```
//!
//! 回执 `ModuleInvokeResult.data` 带 `result`（`created` / `updated` /
//! `deleted` / `already_absent`）、落盘后的 `workspace`（**含 Core 生成的
//! id**）与人读 `message`，`request_id` 原样回显。
//!
//! ## 配对规则（与 `workspace-conversation-delete.ts` 同一套理由）
//!
//! 1. 每次请求生成唯一 `request_id`；
//! 2. `data.team_id` 必须与请求一致；信封注入的 `core` 双方都已知时必须一致；
//! 3. **失败回包没有 `data`**（Core 对 `Err` 统一回 `data:null`），也就没有
//!    `request_id`。`ModuleInvokeResult` 是广播给所有窗口的，"本窗口恰好一条
//!    pending"不能证明它属于本窗口，所以无 id 的回执一律不认领，按各自超时
//!    收敛（超时文案说明「未收到可匹配回执」，并保留表单内容）；
//! 4. 每个请求都有自己的计时器（[`WRITE_TIMEOUT_MS`]，比组件的通用 8s 早
//!    1s）：先拿到模块语义的明确文案，而不是笼统的「操作超时」。

import { ref } from 'vue';
import { sendCommand } from '@echo-agent/panel';
import type { WorkspaceSessionInfo } from '@echo-agent/panel';

/** 工作区模块 id（与 Rust `MODULE_ID` 同值）。 */
export const MODULE_ID = 'echo-agent.workspace';
/** 新建 / 更新工作区（与 Rust `commands::SAVE_SESSION_OP` 同值）。 */
export const SAVE_SESSION_METHOD = 'workspace.saveSession';
/** 删除工作区（与 Rust `commands::DELETE_SESSION_OP` 同值）。 */
export const DELETE_SESSION_METHOD = 'workspace.deleteSession';

/**
 * 回包收敛窗口。
 *
 * 比组件的动作超时（8s）早 1s：让模块语义的明确文案先到，而不是先看到那条
 * 笼统的「操作超时，请检查连接后重试」。
 */
export const WRITE_TIMEOUT_MS = 7_000;

/** 写操作种类。 */
export type SessionWriteKind = 'save' | 'delete';
/** 模块回执的业务结果（都是 `ok:true`）。 */
export type SessionWriteOutcome =
  | 'created'
  | 'updated'
  | 'deleted'
  | 'already_absent'
  /** 业务拒绝（名称为空 / 目录超限 / 落盘失败…）：`message` 是模块原话。 */
  | 'rejected';
export type SessionWriteStatus = 'pending' | 'ok' | 'error';

/** 一次写请求的展示态（按 `request_id` 存放）。 */
export interface SessionWriteEntry {
  status: SessionWriteStatus;
  kind: SessionWriteKind;
  /** 终态的业务结果（`pending` / `error` 时为 `null`）。 */
  outcome: SessionWriteOutcome | null;
  /** 人读提示（失败 / 超时必填；成功也有模块给的一句）。 */
  message: string | null;
  requestId: string;
  teamId: string;
  core: string | null;
  /** 目标工作区 id（新建时请求前不知道 → `null`，成功后取回执里的）。 */
  workspaceId: string | null;
  /** 落盘后的会话（`created` / `updated` 才有；面板据此认领新条目）。 */
  workspace: WorkspaceSessionInfo | null;
  startedAt: number;
}

interface Pending {
  teamId: string;
  core: string | null;
  startedAt: number;
  timer: ReturnType<typeof setTimeout>;
}

const entries = new Map<string, SessionWriteEntry>();
const pending = new Map<string, Pending>();

let counter = 0;

/** 结构版本号：`entries` 是普通 Map，组件依赖它驱动重算。 */
export const sessionWriteRevision = ref(0);

function bump(): void {
  sessionWriteRevision.value += 1;
}

function newRequestId(kind: SessionWriteKind): string {
  const cryptoApi = globalThis.crypto;
  if (cryptoApi && typeof cryptoApi.randomUUID === 'function') {
    return cryptoApi.randomUUID();
  }
  counter += 1;
  const tag = kind === 'save' ? 'ws-save' : 'ws-del';
  return `${tag}-${Date.now().toString(36)}-${counter}-${Math.random().toString(36).slice(2, 10)}`;
}

/** 登记一次请求并挂计时器；返回请求 id，或 `null`（没发出去，条目已是 error）。 */
function dispatch(
  kind: SessionWriteKind,
  teamId: string | null,
  core: string | null,
  payload: Record<string, unknown>,
  workspaceId: string | null,
): string | null {
  if (!teamId) return null;
  const now = Date.now();
  const requestId = newRequestId(kind);
  const entry: SessionWriteEntry = {
    status: 'pending',
    kind,
    outcome: null,
    message: null,
    requestId,
    teamId,
    core,
    workspaceId,
    workspace: null,
    startedAt: now,
  };
  entries.set(requestId, entry);

  const sent = sendCommand(
    {
      InvokeModuleOp: {
        module: MODULE_ID,
        method: kind === 'save' ? SAVE_SESSION_METHOD : DELETE_SESSION_METHOD,
        payload: { team_id: teamId, ...payload, request_id: requestId },
      },
    },
    core ?? undefined,
  );
  if (!sent) {
    // 多上游解析不出目标 / 未连接：当场失败，不登记 pending（否则只会等超时）。
    entry.status = 'error';
    entry.message = '无法路由到 Core（未连接，或尚未确定该人格所属运行区域）';
    bump();
    return null;
  }

  const timer = setTimeout(() => {
    const item = pending.get(requestId);
    if (!item) return;
    pending.delete(requestId);
    const target = entries.get(requestId);
    if (!target || target.status !== 'pending') return;
    target.status = 'error';
    target.message = `${kind === 'save' ? '保存' : '删除'}请求超时：未收到可匹配回执，列表可能未更新。请刷新后重试；当前内容已保留。`;
    bump();
  }, WRITE_TIMEOUT_MS);
  pending.set(requestId, { teamId, core, startedAt: now, timer });
  bump();
  return requestId;
}

/**
 * 新建 / 更新工作区会话。
 *
 * @returns 请求 id（组件据此配对）；`null` = 没发出去（未连接 / 无法路由）。
 */
export function requestSessionSave(
  teamId: string | null,
  core: string | null,
  session: WorkspaceSessionInfo,
): string | null {
  if (!teamId || !session?.name) return null;
  return dispatch('save', teamId, core, { session }, session.id || null);
}

/**
 * 删除工作区会话（幂等：目标已不在时模块回 `already_absent`，不是失败）。
 *
 * @returns 请求 id；`null` = 没发出去。
 */
export function requestSessionDelete(
  teamId: string | null,
  core: string | null,
  workspaceId: string,
): string | null {
  if (!teamId || !workspaceId) return null;
  return dispatch('delete', teamId, core, { workspace_id: workspaceId }, workspaceId);
}

/** 某请求的最近状态（未登记 → `null`）。 */
export function sessionWriteResult(requestId: string | null): SessionWriteEntry | null {
  if (!requestId) return null;
  return entries.get(requestId) ?? null;
}

/** 组件已消费该结果（清掉条目，避免长期累积）。 */
export function clearSessionWrite(requestId: string | null): void {
  if (!requestId) return;
  const item = pending.get(requestId);
  if (item) {
    clearTimeout(item.timer);
    pending.delete(requestId);
  }
  if (entries.delete(requestId)) bump();
}

/**
 * 消费一条事件。返回 `true` = 这是本模块会话写方法的回包（无论配对是否成功），
 * 调用方应拦下、不再进入壳的通用 reducer。
 */
export function consumeSessionWriteResult(event: unknown): boolean {
  const body = (
    event as {
      ModuleInvokeResult?: {
        module?: unknown;
        method?: unknown;
        ok?: unknown;
        data?: unknown;
        error?: unknown;
        core?: unknown;
      };
    } | null
  )?.ModuleInvokeResult;
  if (!body || body.module !== MODULE_ID) return false;
  const method = body.method;
  if (method !== SAVE_SESSION_METHOD && method !== DELETE_SESSION_METHOD) return false;

  const raw = (body.data ?? null) as Record<string, unknown> | null;
  const rawRequestId = raw && typeof raw.request_id === 'string' ? raw.request_id : null;
  // 失败回包没有 `data`（Core 统一回 `data:null`）：不认领，让每个请求按自己的
  // 超时收敛。两个窗口各有一条 pending 时，认领同一条失败会同时错报。
  if (!rawRequestId) return true;
  const requestId = rawRequestId;
  const item = pending.get(requestId);
  if (!item) return true; // 迟到 / 别的窗口 / 已超时：丢弃

  const envelopeCore = typeof body.core === 'string' && body.core ? body.core : null;
  if (envelopeCore && item.core && envelopeCore !== item.core) {
    // 不是发给这个 core 的回包：保留 pending，让它按自己的超时收敛。
    return true;
  }

  clearTimeout(item.timer);
  pending.delete(requestId);
  const entry = entries.get(requestId);
  if (!entry) return true;

  if (body.ok === false) {
    entry.status = 'error';
    entry.message =
      typeof body.error === 'string' && body.error
        ? body.error
        : `${entry.kind === 'save' ? '保存' : '删除'}失败（模块未给出原因）`;
    bump();
    return true;
  }

  const teamId = raw && typeof raw.team_id === 'string' ? raw.team_id : null;
  if (teamId !== item.teamId) {
    entry.status = 'error';
    entry.message = '写回执的 team_id 与请求不一致';
    bump();
    return true;
  }

  const result = raw?.result;
  if (
    result !== 'created' &&
    result !== 'updated' &&
    result !== 'deleted' &&
    result !== 'already_absent' &&
    result !== 'rejected'
  ) {
    entry.status = 'error';
    entry.message = '写回执的 result 不完整（模块版本可能较旧，请一起更新）';
    bump();
    return true;
  }

  const message = typeof raw?.message === 'string' && raw.message ? raw.message : null;
  entry.outcome = result;
  entry.message = message;
  if (result === 'rejected') {
    // 业务拒绝（模块的语义化结果，`ok:true`）：面板按**失败**展示——内容必须
    // 留着让用户改，"名称为空 / 目录超限 / 写盘失败"这类原话正是他要看的。
    entry.status = 'error';
    entry.message = message ?? '模块拒绝了这次写入（未给出原因）';
    bump();
    return true;
  }
  entry.status = 'ok';
  if (typeof raw?.workspace_id === 'string' && raw.workspace_id) {
    entry.workspaceId = raw.workspace_id;
  }
  const workspace = raw?.workspace as WorkspaceSessionInfo | undefined;
  if (workspace && typeof workspace === 'object') entry.workspace = workspace;
  bump();
  return true;
}

/** 清空投影与所有 pending（断连 / 重连 = 新基线，旧计时器不得改新状态）。 */
export function resetSessionWrites(): void {
  for (const item of pending.values()) clearTimeout(item.timer);
  pending.clear();
  entries.clear();
  bump();
}
