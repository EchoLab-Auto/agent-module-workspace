//! 提交图覆盖面板的契约测试。
//!
//! 覆盖四条最容易回退的路径：挂载即请求（工作区 id 而不是对话会话 id）、
//! 回包渲染（泳道 / refs chip / 行展开详情）、目录意图（从卡上带过来的目录）、
//! 以及"任何失败都不白屏"（目录级 error / 请求级 reject / 空仓库）。

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { nextTick } from 'vue';
import { flushPromises, mount } from '@vue/test-utils';

vi.mock('@echo-agent/panel', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@echo-agent/panel')>();
  return {
    ...actual,
    sendCommand: vi.fn(() => true),
    sendPending: vi.fn(),
  };
});

import WorkspaceGitGraph from '../components/git/WorkspaceGitGraph.vue';
import { sendCommand, state } from '@echo-agent/panel';
import type { WorkspaceGitInfo, WorkspaceSessionInfo } from '@echo-agent/panel';
import { applyGit, resetCaches, workspace } from '../workspace-store';
import { consumeGitGraphResult, resetGitGraphClientForTest } from '../git-graph-client';
import { resetGitGraphIntentForTest, setGitGraphIntent } from '../git-graph-intent';

interface GraphPayload {
  team_id: string | null;
  session_id: string;
  directory: string;
  limit?: number;
  skip?: number;
  request_id: string;
}

function session(over: Partial<WorkspaceSessionInfo> = {}): WorkspaceSessionInfo {
  return {
    id: 'proj',
    name: '项目',
    description: '',
    directories: ['/repo/one', '/repo/two'],
    ...over,
  } as WorkspaceSessionInfo;
}

function gitInfo(over: Partial<WorkspaceGitInfo> = {}): WorkspaceGitInfo {
  return {
    directory: '/repo/one',
    is_repo: true,
    branch: 'main',
    ahead: 0,
    behind: 0,
    staged: 0,
    modified: 0,
    untracked: 0,
    changed_files: [],
    changed_entries: [],
    stash: 0,
    ...over,
  } as WorkspaceGitInfo;
}

function commit(hash: string, parents: string[] = [], over: Record<string, unknown> = {}) {
  return {
    hash,
    parents,
    author: 'Echo',
    time: '2026-11-27T10:00:00+08:00',
    refs: [],
    subject: `subject ${hash}`,
    ...over,
  };
}

/** 本次测试里发出的提交图请求（按顺序）。 */
function graphCalls(): GraphPayload[] {
  return vi
    .mocked(sendCommand)
    .mock.calls.map((call) => call[0] as Record<string, unknown>)
    .filter((command): command is { InvokeModuleOp: { payload: GraphPayload } } =>
      Boolean(command && 'InvokeModuleOp' in command),
    )
    .map((command) => command.InvokeModuleOp.payload);
}

function lastPayload(): GraphPayload {
  const calls = graphCalls();
  return calls[calls.length - 1]!;
}

/** 按 request_id 回一帧模块回包（走真实的 `consumeGitGraphResult` 配对）。 */
function respond(payload: GraphPayload, data: Record<string, unknown> = {}): void {
  consumeGitGraphResult({
    ModuleInvokeResult: {
      module: 'echo-agent.workspace',
      method: 'workspace.gitGraph',
      ok: true,
      data: {
        request_id: payload.request_id,
        directory: payload.directory,
        is_repo: true,
        head: 'abcdef0123456789',
        branch: 'main',
        commits: [commit('abcdef0123456789')],
        truncated: false,
        error: null,
        ...data,
      },
    },
  });
}

function mountView(props: Partial<{ teamId: string | null; sessionId: string; core: string | null }> = {}) {
  return mount(WorkspaceGitGraph, {
    props: {
      teamId: 'base',
      sessionId: 'local:tui::local_user',
      core: null,
      ...props,
    },
  });
}

beforeEach(() => {
  vi.mocked(sendCommand).mockClear();
  vi.mocked(sendCommand).mockReturnValue(true);
  resetGitGraphClientForTest();
  resetGitGraphIntentForTest();
  resetCaches();
  state.connected = true;
  state.teams = [];
  state.activeRegion = null;
  state.activeTeamId = 'base';
  state.windowSessionId = 'local:tui::local_user';
  workspace.teamId = 'base';
  workspace.core = null;
  workspace.sessions = [session()];
  workspace.active = 'proj';
  workspace.activeConversation = 'workspace';
});

afterEach(() => {
  resetGitGraphClientForTest();
  resetGitGraphIntentForTest();
});

describe('提交图视图：数据与目录', () => {
  it('挂载即请求：session_id 是工作区 id（不是对话会话 id）', async () => {
    const wrapper = mountView({ sessionId: 'local:workspace:proj:local_user' });
    await nextTick();
    const payload = lastPayload();
    expect(payload.team_id).toBe('base');
    expect(payload.session_id).toBe('proj');
    expect(payload.directory).toBe('/repo/one');
    expect(payload.limit).toBe(120);
    wrapper.unmount();
  });

  it('有 git 快照时只列 is_repo 目录，并显示分支与 HEAD 短 hash', async () => {
    applyGit(
      {
        session_id: 'proj',
        team_id: 'base',
        directories: [
          gitInfo({ directory: '/repo/one', branch: 'dev', last_commit: 'abc1234 subject' }),
          gitInfo({ directory: '/repo/two', is_repo: false, branch: null }),
        ],
      },
      null,
    );
    const wrapper = mountView();
    await flushPromises();

    const dirs = wrapper.findAll('.wgg-dir');
    expect(dirs).toHaveLength(1);
    expect(dirs[0].text()).toContain('one');
    expect(dirs[0].text()).toContain('dev');
    expect(dirs[0].text()).toContain('abc1234');
    expect(lastPayload().directory).toBe('/repo/one');
    wrapper.unmount();
  });

  it('目录意图优先选中该目录；已挂载时更新意图也会切过去', async () => {
    setGitGraphIntent('/repo/two');
    const wrapper = mountView();
    await nextTick();
    expect(lastPayload().directory).toBe('/repo/two');

    // 模拟"已经停在提交图视图，又去点另一张卡的图"：不重建组件，只变意图。
    setGitGraphIntent('/repo/one');
    await nextTick();
    expect(lastPayload().directory).toBe('/repo/one');
    wrapper.unmount();
  });

  it('没有激活的工作区会话：空态一句话，不发请求', async () => {
    workspace.active = null;
    state.windowSessionId = 'local:tui::local_user';
    const wrapper = mountView();
    await nextTick();
    expect(wrapper.text()).toContain('当前没有激活的工作区会话');
    expect(graphCalls()).toHaveLength(0);
    wrapper.unmount();
  });
});

describe('提交图视图：渲染与交互', () => {
  it('渲染泳道 / refs chip / subject / 作者，点行展开完整详情', async () => {
    const wrapper = mountView();
    await nextTick();
    respond(lastPayload(), {
      head: 'abcdef0123456789',
      branch: 'main',
      commits: [
        commit('abcdef0123456789', ['aaaaaaa1111111', 'bbbbbbb2222222'], {
          refs: ['HEAD -> main', 'tag: v1.0'],
          subject: 'merge work',
          author: 'Echo',
        }),
        commit('aaaaaaa1111111', ['ccccccc3333333'], { subject: 'main side' }),
        commit('bbbbbbb2222222', ['ccccccc3333333'], { subject: 'side branch' }),
        commit('ccccccc3333333', [], { subject: 'root' }),
      ],
    });
    await flushPromises();

    expect(wrapper.findAll('.wgg-row')).toHaveLength(4);
    expect(wrapper.find('.wgg-subject').text()).toBe('merge work');
    expect(wrapper.find('.wgg-chip--head').text()).toBe('main');
    expect(wrapper.find('.wgg-chip--tag').text()).toBe('v1.0');
    expect(wrapper.find('.wgg-hash').text()).toBe('abcdef0');
    // 图列宽 = 左留白 18 + 两条泳道 × 22 + 右留白 8 = 70px；
    // merge 行只有第二父是 merge 边。
    expect(wrapper.find('.wgg-graph').attributes('width')).toBe('70');
    expect(wrapper.findAll('.wgg-line--merge')).toHaveLength(1);
    expect(wrapper.find('.wgg-meta').text()).toContain('Echo');

    // 点行展开：完整 hash / 作者 / 绝对时间 / 父提交数
    await wrapper.find('.wgg-row').trigger('click');
    const detail = wrapper.find('.wgg-detail');
    expect(detail.exists()).toBe(true);
    expect(detail.find('.wgg-detail__hash').text()).toBe('abcdef0123456789');
    expect(detail.text()).toContain('Echo');
    expect(detail.text()).toContain('父提交 2 个');
    expect(detail.find('.wgg-detail__time').attributes('title')).toBe('2026-11-27T10:00:00+08:00');

    // 再点收起
    await wrapper.find('.wgg-row').trigger('click');
    expect(wrapper.find('.wgg-detail').exists()).toBe(false);
    wrapper.unmount();
  });

  it('truncated 时出现「再取更多」：skip=已取条数，追加而不是替换', async () => {
    const wrapper = mountView();
    await nextTick();
    respond(lastPayload(), {
      commits: [commit('1111111'), commit('2222222')],
      truncated: true,
    });
    await flushPromises();
    expect(wrapper.findAll('.wgg-row')).toHaveLength(2);
    expect(wrapper.find('.wgg-more').text()).toBe('再取更多');

    await wrapper.find('.wgg-more').trigger('click');
    const more = lastPayload();
    expect(more.skip).toBe(2);
    respond(more, {
      commits: [commit('3333333'), commit('2222222')], // 含一条重复，去重后只加一条
      truncated: false,
    });
    await flushPromises();

    expect(wrapper.findAll('.wgg-row')).toHaveLength(3);
    expect(wrapper.find('.wgg-more').exists()).toBe(false);
    wrapper.unmount();
  });
});

describe('提交图视图：失败不白屏', () => {
  it('目录级 error（不是 git 仓库）直接显示，并给重试', async () => {
    const wrapper = mountView();
    await nextTick();
    respond(lastPayload(), {
      is_repo: false,
      head: null,
      branch: null,
      commits: [],
      truncated: false,
      error: '不是 git 仓库',
    });
    await flushPromises();

    expect(wrapper.find('.wgg-error').text()).toContain('不是 git 仓库');
    const before = graphCalls().length;
    await wrapper.find('.wgg-retry').trigger('click');
    expect(graphCalls().length).toBe(before + 1);
    expect(wrapper.findAll('.wgg-row')).toHaveLength(0);
    wrapper.unmount();
  });

  it('请求级失败（未连接 / 无法路由）显示原因，不留下加载态', async () => {
    vi.mocked(sendCommand).mockReturnValueOnce(false);
    const wrapper = mountView();
    await flushPromises();

    expect(wrapper.find('.wgg-error').text()).toContain('无法路由');
    expect(wrapper.find('.wgg-retry').exists()).toBe(true);
    // 不是永久"读取中…"
    expect(wrapper.text()).not.toContain('读取中…');
    wrapper.unmount();
  });

  it('空仓库：说明还没有提交（不是白屏）', async () => {
    const wrapper = mountView();
    await nextTick();
    respond(lastPayload(), { commits: [], truncated: false });
    await flushPromises();

    expect(wrapper.text()).toContain('该仓库还没有提交');
    wrapper.unmount();
  });
});
