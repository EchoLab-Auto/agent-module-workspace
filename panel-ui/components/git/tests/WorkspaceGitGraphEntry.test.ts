//! Git 状态卡 →「提交图」入口的契约测试。
//!
//! 入口只在**本机仓库行**出现：非仓库没有历史可看；跨机目录这一版后端直接
//! 回"暂不支持"，给一个注定报错的按钮比不给更糟。点击必须做两件事：把目录
//! 记成一次性意图（面板据此选中该目录），并请壳打开提交图**覆盖面板**
//! （悬浮在消息区之上，不是顶栏一级视图——2026-11 用户明确要求）。

import { beforeEach, describe, expect, it, vi } from 'vitest';
import { nextTick } from 'vue';
import { mount } from '@vue/test-utils';

vi.mock('@echo-agent/panel', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@echo-agent/panel')>();
  return {
    ...actual,
    sendCommand: vi.fn(),
    sendPending: vi.fn(),
    setEntryOverlay: vi.fn(),
  };
});

import WorkspaceGitCard from '../WorkspaceGitCard.vue';
import { setEntryOverlay, state } from '@echo-agent/panel';
import type { WorkspaceGitInfo, WorkspaceSessionInfo } from '@echo-agent/panel';
import { applyGit, resetCaches } from '../../../workspace-store';
import { resetGitGraphIntentForTest, takeGitGraphIntent } from '../../../git-graph-intent';

function info(over: Partial<WorkspaceGitInfo> = {}): WorkspaceGitInfo {
  return {
    directory: '/srv/a',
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

function workspace(over: Partial<WorkspaceSessionInfo> = {}): WorkspaceSessionInfo {
  return {
    id: 'core',
    name: '框架',
    description: '',
    directories: ['/srv/a'],
    ...over,
  } as WorkspaceSessionInfo;
}

function mountWith(dirs: WorkspaceGitInfo[], session = workspace()) {
  applyGit({ session_id: 'core', team_id: null, directories: dirs }, null);
  return mount(WorkspaceGitCard, { props: { teamId: 'EchoCode', session } });
}

beforeEach(() => {
  vi.mocked(setEntryOverlay).mockClear();
  state.connected = true;
  state.activeRegion = null;
  state.teams = [];
  resetCaches();
  resetGitGraphIntentForTest();
});

describe('Git 状态卡的「图」入口', () => {
  it('本机仓库行有入口，非仓库与跨机目录没有', async () => {
    const wrapper = mountWith([
      info({ directory: '/srv/a', branch: 'main' }),
      info({ directory: '/srv/plain', is_repo: false, branch: null }),
      info({ directory: 'node://peer/root/repo', branch: 'main' }),
    ]);
    await nextTick();

    const rows = wrapper.findAll('.wgc-row');
    // 多目录默认收起：先展开两个仓库行（非仓库行点了也不展开）。
    await rows[0].trigger('click');
    await rows[2].trigger('click');

    const graphButtons = wrapper.findAll('.wgc-graph');
    expect(graphButtons).toHaveLength(1);
    expect(graphButtons[0].attributes('role')).toBe('button');
    expect(graphButtons[0].attributes('tabindex')).toBe('0');
    expect(graphButtons[0].attributes('aria-label')).toBe('打开提交图');
    expect(graphButtons[0].attributes('title')).toContain('提交图');
    wrapper.unmount();
  });

  it('点击带上目录意图并请壳打开 extension:<扩展>:gitgraph 覆盖面板', async () => {
    const wrapper = mountWith([info({ directory: '/srv/a', branch: 'main' })]);
    await nextTick();

    await wrapper.find('.wgc-graph').trigger('click');

    expect(vi.mocked(setEntryOverlay)).toHaveBeenCalledTimes(1);
    expect(vi.mocked(setEntryOverlay).mock.calls[0][0]).toBe(
      'extension:echo-agent.workspace:gitgraph',
    );
    expect(takeGitGraphIntent()).toBe('/srv/a');
    // 意图取一次即清：面板不会因为上次看的是谁而第二次跳过去。
    expect(takeGitGraphIntent()).toBeNull();
    wrapper.unmount();
  });

  it('键盘 Enter 等价于点击（且不冒泡去展开行）', async () => {
    const wrapper = mountWith([info({ directory: '/srv/a', branch: 'main' })]);
    await nextTick();

    await wrapper.find('.wgc-graph').trigger('keydown', { key: 'Enter' });

    expect(vi.mocked(setEntryOverlay)).toHaveBeenCalledTimes(1);
    expect(takeGitGraphIntent()).toBe('/srv/a');
    // 入口的 keydown 带 `.stop`：行不应因此切换展开态。
    expect(wrapper.find('.wgc-row').attributes('aria-expanded')).toBe('true');
    wrapper.unmount();
  });
});
