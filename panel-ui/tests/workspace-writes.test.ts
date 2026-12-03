//! 会话写通道（`workspace-writes.ts`）的配对规则。
//!
//! 这些规则是 2026-12 修「新建必超时 / 编辑被无关广播当成功 / 删除把确认框
//! 停留时间算进超时」的骨架，值得逐条钉住：
//!
//! 1. 请求发出即登记，回执按 `request_id` 配对（不靠"方法名唯一"这种一并发
//!    就崩的假设）；
//! 2. `created` / `updated` / `deleted` / `already_absent` 是 `ok`；
//! 3. `rejected` 是**业务拒绝**（模块 `ok:true`），按失败展示模块原话 —— 内容
//!    要留在表单里让用户改；
//! 4. `ok:false`（载荷写错一类的硬失败）也按失败展示 `error` 原话；
//! 5. **没有 `request_id` 的回执一律不认领**：`ModuleInvokeResult` 广播给所有
//!    窗口，两个窗口各有一条 pending 时会同时错认同一条失败；
//! 6. 信封 `core` 与请求不一致 → 不认领，让请求按自己的超时收敛；
//! 7. 超时给明确文案（未收到可匹配回执），不会永远转圈；
//! 8. `resetSessionWrites()` 断连即作废（旧计时器不得改新状态）。

import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

vi.mock('@echo-agent/panel', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@echo-agent/panel')>();
  return { ...actual, sendCommand: vi.fn(() => true) };
});

import { sendCommand } from '@echo-agent/panel';
import type { WorkspaceSessionInfo } from '@echo-agent/panel';
import {
  DELETE_SESSION_METHOD,
  MODULE_ID,
  SAVE_SESSION_METHOD,
  WRITE_TIMEOUT_MS,
  clearSessionWrite,
  consumeSessionWriteResult,
  requestSessionDelete,
  requestSessionSave,
  resetSessionWrites,
  sessionWriteResult,
} from '../workspace-writes';

const TEAM = 'EchoCode';

const SESSION: WorkspaceSessionInfo = {
  id: '',
  name: 'Proj',
  directories: ['/srv/proj'],
};

/** 取最近一次发出去的写请求（模块方法 + 载荷）。 */
function lastOp(): { method: string; payload: Record<string, any> } {
  const calls = vi.mocked(sendCommand).mock.calls;
  expect(calls.length).toBeGreaterThan(0);
  const command = calls[calls.length - 1]![0] as Record<string, any>;
  const op = command.InvokeModuleOp;
  expect(op.module).toBe(MODULE_ID);
  return { method: op.method, payload: op.payload };
}

function result(
  method: string,
  data: Record<string, unknown> | null,
  options: { ok?: boolean; error?: string; core?: string | null } = {},
): unknown {
  return {
    ModuleInvokeResult: {
      module: MODULE_ID,
      method,
      ok: options.ok ?? true,
      data,
      error: options.error,
      ...(options.core !== undefined ? { core: options.core } : {}),
    },
  };
}

describe('workspace-writes 配对', () => {
  beforeEach(() => {
    vi.mocked(sendCommand).mockClear();
    vi.mocked(sendCommand).mockReturnValue(true);
    resetSessionWrites();
  });

  afterEach(() => {
    vi.useRealTimers();
    resetSessionWrites();
  });

  it('保存请求：走 workspace.saveSession，带 team_id / session / request_id', () => {
    const requestId = requestSessionSave(TEAM, null, SESSION);
    expect(requestId).toBeTruthy();
    const op = lastOp();
    expect(op.method).toBe(SAVE_SESSION_METHOD);
    expect(op.payload.team_id).toBe(TEAM);
    expect(op.payload.session.name).toBe('Proj');
    expect(op.payload.request_id).toBe(requestId);
  });

  it('created 回执：ok + 落盘后的会话（含 Core 生成的 id）', () => {
    const requestId = requestSessionSave(TEAM, null, SESSION)!;
    consumeSessionWriteResult(
      result(SAVE_SESSION_METHOD, {
        team_id: TEAM,
        request_id: requestId,
        workspace_id: 'proj',
        result: 'created',
        message: '已创建工作区「Proj」（proj）',
        workspace: { id: 'proj', name: 'Proj', directories: ['/srv/proj'] },
      }),
    );
    const entry = sessionWriteResult(requestId)!;
    expect(entry.status).toBe('ok');
    expect(entry.outcome).toBe('created');
    // 这条 id 是面板"认领新条目"的唯一依据（此前靠 `id === 'new'` 猜，永远猜不中）。
    expect(entry.workspaceId).toBe('proj');
    expect(entry.workspace?.id).toBe('proj');
    expect(entry.message).toContain('已创建');
  });

  it('rejected 回执：按失败展示模块原话（业务拒绝不是传输失败）', () => {
    const requestId = requestSessionSave(TEAM, null, SESSION)!;
    consumeSessionWriteResult(
      result(SAVE_SESSION_METHOD, {
        team_id: TEAM,
        request_id: requestId,
        workspace_id: null,
        result: 'rejected',
        message: '工作区目录最多 8 个',
      }),
    );
    const entry = sessionWriteResult(requestId)!;
    expect(entry.status).toBe('error');
    expect(entry.outcome).toBe('rejected');
    expect(entry.message).toBe('工作区目录最多 8 个');
  });

  it('ok:false 且无 data：不认领（广播给所有窗口，认领会集体错报）→ 按超时收敛', () => {
    vi.useFakeTimers();
    const requestId = requestSessionDelete(TEAM, null, 'proj')!;
    // 失败回执没有 request_id：Core 对 Err 统一回 data:null。
    const claimed = consumeSessionWriteResult(
      result(DELETE_SESSION_METHOD, null, { ok: false, error: '写盘失败：权限不足' }),
    );
    expect(claimed, '本模块的回包要拦下，不进壳的通用 reducer').toBe(true);
    expect(sessionWriteResult(requestId)!.status, '不认领 → 仍是 pending').toBe('pending');

    vi.advanceTimersByTime(WRITE_TIMEOUT_MS);
    const entry = sessionWriteResult(requestId)!;
    expect(entry.status).toBe('error');
    expect(entry.message).toContain('未收到可匹配回执');
  });

  it('信封 core 与请求不一致：不认领，保留 pending', () => {
    const requestId = requestSessionDelete(TEAM, 'core-a', 'proj')!;
    consumeSessionWriteResult(
      result(
        DELETE_SESSION_METHOD,
        { team_id: TEAM, workspace_id: 'proj', request_id: requestId, result: 'deleted' },
        { core: 'core-b' },
      ),
    );
    expect(sessionWriteResult(requestId)!.status).toBe('pending');
  });

  it('team_id 不一致的回执：报错（错配的写结果不能当成自己的）', () => {
    const requestId = requestSessionDelete(TEAM, null, 'proj')!;
    consumeSessionWriteResult(
      result(DELETE_SESSION_METHOD, {
        team_id: 'Other',
        workspace_id: 'proj',
        request_id: requestId,
        result: 'deleted',
      }),
    );
    const entry = sessionWriteResult(requestId)!;
    expect(entry.status).toBe('error');
    expect(entry.message).toContain('team_id');
  });

  it('未知 result：按失败提示模块版本较旧（不静默当成功）', () => {
    const requestId = requestSessionDelete(TEAM, null, 'proj')!;
    consumeSessionWriteResult(
      result(DELETE_SESSION_METHOD, {
        team_id: TEAM,
        workspace_id: 'proj',
        request_id: requestId,
        result: 'whatever',
      }),
    );
    const entry = sessionWriteResult(requestId)!;
    expect(entry.status).toBe('error');
    expect(entry.message).toContain('较旧');
  });

  it('别的模块 / 别的方法的回包：不认领（交给别的消费者）', () => {
    expect(
      consumeSessionWriteResult({
        ModuleInvokeResult: { module: 'echo-agent.workspace', method: 'workspace.overview', ok: true, data: {} },
      }),
    ).toBe(false);
    expect(
      consumeSessionWriteResult({
        ModuleInvokeResult: { module: 'other.module', method: SAVE_SESSION_METHOD, ok: true, data: {} },
      }),
    ).toBe(false);
  });

  it('发送失败（未连接 / 无法路由）：当场 error，不挂 pending', () => {
    vi.mocked(sendCommand).mockReturnValueOnce(false);
    const requestId = requestSessionSave(TEAM, null, SESSION);
    expect(requestId, '没发出去就没有请求 id').toBeNull();
  });

  it('resetSessionWrites：断连后旧回执不再改状态', () => {
    const requestId = requestSessionSave(TEAM, null, SESSION)!;
    resetSessionWrites();
    consumeSessionWriteResult(
      result(SAVE_SESSION_METHOD, {
        team_id: TEAM,
        request_id: requestId,
        workspace_id: 'proj',
        result: 'created',
        message: '已创建',
        workspace: { id: 'proj', name: 'Proj', directories: [] },
      }),
    );
    expect(sessionWriteResult(requestId), '新基线里不该再有这条投影').toBeNull();
  });

  it('clearSessionWrite：消费后清掉条目（避免长期累积）', () => {
    const requestId = requestSessionDelete(TEAM, null, 'proj')!;
    consumeSessionWriteResult(
      result(DELETE_SESSION_METHOD, {
        team_id: TEAM,
        workspace_id: 'proj',
        request_id: requestId,
        result: 'deleted',
        message: '已删除工作区「proj」',
      }),
    );
    expect(sessionWriteResult(requestId)!.outcome).toBe('deleted');
    clearSessionWrite(requestId);
    expect(sessionWriteResult(requestId)).toBeNull();
  });
});
