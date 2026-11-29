//! `workspace.gitGraph` 请求 / 回包配对的契约测试。
//!
//! 只读请求也会出错，但错的形态与写操作不同：没有"落账"问题，只有"串包"
//! 问题——并发两个目录时把 A 的图显示在 B 上，用户会以为仓库历史错了。
//! 因此这里钉住：唯一 request_id、未命中不落账、ok:false / 超时 / 无法路由
//! 都以明确 Error 收敛、并发请求各拿各的结果。

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('@echo-agent/panel', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@echo-agent/panel')>();
  return { ...actual, sendCommand: vi.fn(() => true) };
});

import { sendCommand } from '@echo-agent/panel';
import {
  GIT_GRAPH_METHOD,
  GIT_GRAPH_TIMEOUT_MS,
  MODULE_ID,
  consumeGitGraphResult,
  pendingGitGraphCount,
  requestGitGraph,
  resetGitGraphClientForTest,
} from '../git-graph-client';

type Command = {
  InvokeModuleOp: {
    module: string;
    method: string;
    payload: {
      team_id: string | null;
      session_id: string;
      directory: string;
      limit?: number;
      skip?: number;
      request_id: string;
    };
  };
};

function sent(): Command[] {
  return vi.mocked(sendCommand).mock.calls.map((call) => call[0] as Command);
}

function lastRequestId(): string {
  const all = sent();
  return all[all.length - 1]!.InvokeModuleOp.payload.request_id;
}

function frame(
  requestId: string | null,
  data: Record<string, unknown> | null,
  options: { ok?: boolean; error?: string; core?: string | null } = {},
): unknown {
  return {
    ModuleInvokeResult: {
      module: MODULE_ID,
      method: GIT_GRAPH_METHOD,
      ok: options.ok ?? true,
      data: data === null ? null : { request_id: requestId, ...data },
      error: options.error,
      ...(options.core !== undefined ? { core: options.core } : {}),
    },
  };
}

function commit(hash: string, over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    hash,
    parents: [],
    author: 'Echo',
    time: '2026-11-27T10:00:00+08:00',
    refs: [],
    subject: `subject ${hash}`,
    ...over,
  };
}

beforeEach(() => {
  resetGitGraphClientForTest();
  vi.mocked(sendCommand).mockClear();
  vi.mocked(sendCommand).mockReturnValue(true);
});

afterEach(() => {
  resetGitGraphClientForTest();
  vi.useRealTimers();
});

describe('请求形状', () => {
  it('发通用调用通道：模块 id + 方法名 + 工作区 id + request_id', () => {
    const promise = requestGitGraph({
      teamId: 't',
      sessionId: 'proj',
      directory: '/repo',
      limit: 120,
    });
    const command = sent()[0]!;
    expect(command.InvokeModuleOp.module).toBe(MODULE_ID);
    expect(command.InvokeModuleOp.method).toBe(GIT_GRAPH_METHOD);
    expect(command.InvokeModuleOp.payload).toMatchObject({
      team_id: 't',
      session_id: 'proj',
      directory: '/repo',
      limit: 120,
      request_id: lastRequestId(),
    });
    // limit 缺省时不应把 undefined 写进载荷（JSON 里会消失，语义模糊）。
    void requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    expect('limit' in sent()[1]!.InvokeModuleOp.payload).toBe(false);
    resetGitGraphClientForTest();
    void promise.catch(() => {});
  });

  it('无法路由（sendCommand=false）：当场 reject，不留 pending', async () => {
    vi.mocked(sendCommand).mockReturnValueOnce(false);
    await expect(
      requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' }),
    ).rejects.toThrow(/无法路由/);
    expect(pendingGitGraphCount()).toBe(0);
  });

  it('缺工作区 / 目录：直接 reject，不发命令', async () => {
    await expect(
      requestGitGraph({ teamId: 't', sessionId: '', directory: '/repo' }),
    ).rejects.toThrow(/缺少工作区或目录/);
    expect(sendCommand).not.toHaveBeenCalled();
  });
});

describe('回包配对', () => {
  it('正常回包：按 request_id 命中并归一字段', async () => {
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    const id = lastRequestId();
    const consumed = consumeGitGraphResult(
      frame(id, {
        directory: '/repo',
        is_repo: true,
        head: 'abcdef0123456',
        branch: 'main',
        truncated: true,
        commits: [
          commit('abcdef0123456', {
            parents: ['p1'],
            refs: ['HEAD -> main', 'tag: v1'],
            subject: 'fix something',
          }),
        ],
      }),
    );
    expect(consumed).toBe(true);
    const result = await promise;
    expect(result).toMatchObject({
      directory: '/repo',
      isRepo: true,
      head: 'abcdef0123456',
      branch: 'main',
      truncated: true,
      error: null,
    });
    expect(result.commits).toEqual([
      {
        hash: 'abcdef0123456',
        parents: ['p1'],
        author: 'Echo',
        time: '2026-11-27T10:00:00+08:00',
        refs: ['HEAD -> main', 'tag: v1'],
        subject: 'fix something',
      },
    ]);
  });

  it('目录级错误（ok:true + error）也 resolve：视图要能显示"不是 git 仓库"', async () => {
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/not-repo' });
    consumeGitGraphResult(
      frame(lastRequestId(), {
        directory: '/not-repo',
        is_repo: false,
        head: null,
        branch: null,
        commits: [],
        truncated: false,
        error: '不是 git 仓库',
      }),
    );
    await expect(promise).resolves.toMatchObject({ isRepo: false, error: '不是 git 仓库' });
  });

  it('request_id 不匹配的回包被忽略（请求继续等自己的回包）', async () => {
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    const id = lastRequestId();
    expect(consumeGitGraphResult(frame('g-does-not-exist', { directory: '/repo' }))).toBe(true);
    expect(pendingGitGraphCount()).toBe(1);

    consumeGitGraphResult(frame(id, { directory: '/repo', is_repo: true, commits: [] }));
    await expect(promise).resolves.toMatchObject({ directory: '/repo', commits: [] });
  });

  it('与本模块无关的事件返回 false（不抢壳的 reducer）', () => {
    expect(consumeGitGraphResult({ WorkspaceGitStatus: { session_id: 'x', directories: [] } })).toBe(
      false,
    );
    expect(
      consumeGitGraphResult({
        ModuleInvokeResult: { module: MODULE_ID, method: 'workspace.deleteConversation' },
      }),
    ).toBe(false);
    expect(
      consumeGitGraphResult({
        ModuleInvokeResult: { module: 'other.module', method: GIT_GRAPH_METHOD },
      }),
    ).toBe(false);
  });

  it('ok:false（带 id）→ reject 带模块原因', async () => {
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    consumeGitGraphResult(
      frame(lastRequestId(), null, { ok: false, error: '工作区会话不存在' }),
    );
    await expect(promise).rejects.toThrow('工作区会话不存在');
    expect(pendingGitGraphCount()).toBe(0);
  });

  it('ok:false（无 id，单一 pending）→ 按它收敛，而不是干等 12 秒', async () => {
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    expect(consumeGitGraphResult(frame(null, null, { ok: false, error: '目录不可读' }))).toBe(true);
    await expect(promise).rejects.toThrow('目录不可读');
  });

  it('ok:false（无 id，多个 pending）→ 不认领，各自超时', () => {
    requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/a' }).catch(() => {});
    requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/b' }).catch(() => {});
    consumeGitGraphResult(frame(null, null, { ok: false, error: '无法归属' }));
    expect(pendingGitGraphCount()).toBe(2);
  });

  it('回包目录与请求不一致 → reject（协议层串包）', async () => {
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    consumeGitGraphResult(frame(lastRequestId(), { directory: '/elsewhere', is_repo: true }));
    await expect(promise).rejects.toThrow(/目录与请求不一致/);
  });

  it('信封 core 与请求不一致 → 不认领（多上游）', async () => {
    const promise = requestGitGraph({
      teamId: 't',
      sessionId: 'proj',
      directory: '/repo',
      core: 'core-a',
    });
    const id = lastRequestId();
    consumeGitGraphResult(frame(id, { directory: '/repo' }, { core: 'core-b' }));
    expect(pendingGitGraphCount()).toBe(1);
    consumeGitGraphResult(frame(id, { directory: '/repo', is_repo: true }, { core: 'core-a' }));
    await expect(promise).resolves.toMatchObject({ directory: '/repo' });
  });
});

describe('超时与并发', () => {
  it('12 秒无回包 → reject 明确说明超时', async () => {
    vi.useFakeTimers();
    const promise = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/repo' });
    const settled = promise.catch((error: Error) => error);
    await vi.advanceTimersByTimeAsync(GIT_GRAPH_TIMEOUT_MS);
    const error = await settled;
    expect(error).toBeInstanceOf(Error);
    expect((error as Error).message).toContain('超时');
    expect((error as Error).message).toContain('/repo');
    expect(pendingGitGraphCount()).toBe(0);
  });

  it('并发两个目录：回包乱序到达也各拿各的', async () => {
    const first = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/a' });
    const firstId = lastRequestId();
    const second = requestGitGraph({ teamId: 't', sessionId: 'proj', directory: '/b' });
    const secondId = lastRequestId();
    expect(firstId).not.toBe(secondId);

    // 后发的先回。
    consumeGitGraphResult(
      frame(secondId, {
        directory: '/b',
        is_repo: true,
        branch: 'dev',
        commits: [commit('bbb', { subject: 'b commit' })],
      }),
    );
    consumeGitGraphResult(
      frame(firstId, {
        directory: '/a',
        is_repo: true,
        branch: 'main',
        commits: [commit('aaa', { subject: 'a commit' })],
      }),
    );

    await expect(first).resolves.toMatchObject({ directory: '/a', branch: 'main' });
    await expect(second).resolves.toMatchObject({ directory: '/b', branch: 'dev' });
    expect((await first).commits[0]!.hash).toBe('aaa');
    expect((await second).commits[0]!.hash).toBe('bbb');
  });
});
