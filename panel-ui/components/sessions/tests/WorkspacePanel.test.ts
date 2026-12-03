//! 工作区会话面板契约（workspace 模块，2026-09-13）。
//!
//! 面板按 team 寻址（去主智能体后会话类命令 team_id 必填）：
//! - 打开面板即请求会话列表（git 状态已迁至边栏 Git 卡片，2026-10）；
//! - 新建/编辑经模块私有写方法 `workspace.saveSession` 提交（目录按行解析为
//!   列表）；成败由**回执**决定，不再靠列表广播猜（2026-12）；
//! - 激活/取消激活经 `ActivateWorkspaceSession`；
//! - team 未选择时不发任何命令（Core 会拒绝无 team_id 的请求）。

import { describe, it, expect, beforeEach, vi } from 'vitest';
import { nextTick } from 'vue';
import { mount } from '@vue/test-utils';

vi.mock('@echo-agent/panel', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@echo-agent/panel')>();
  const sendCommand = vi.fn();
  return {
    ...actual,
    sendCommand,
    // sendPending = 登记加载跟踪 + 发命令（生产语义）：测试等价转发，
    // 调用记录并入 sendCommand 的 mock，请求类断言无需两处查。
    sendPending: vi.fn((command: unknown) => sendCommand(command as never)),
  };
});

import WorkspacePanel from '../WorkspacePanel.vue';
import { state } from '@echo-agent/panel';
import { releasePending, trackRequest } from '@echo-agent/panel';
import { sendCommand } from '@echo-agent/panel';
import type { WorkspaceSessionInfo } from '@echo-agent/panel';
import { notifyChanged, workspace } from '../../../workspace-store';
import {
  MODULE_ID,
  SAVE_SESSION_METHOD,
  consumeSessionWriteResult,
  resetSessionWrites,
} from '../../../workspace-writes';

function seed(
  sessions: WorkspaceSessionInfo[],
  active: string | null = null,
  team = 'EchoCode',
  core: string | null = null,
) {
  workspace.sessions = sessions;
  workspace.active = active;
  workspace.teamId = team;
  // core 也要对齐：面板的 `fresh` 判据是 `(workspace.core) === (state.activeRegion)`，
  // 种子只改 team 会留下一份"属于别的 core"的投影，组件按设计拒绝渲染。
  workspace.core = core;
  workspace.gitBySession = {};
  workspace.files = {};
  state.connected = true;
  // 直接写投影必须显式通知（`workspace` 不是响应式对象）。
  notifyChanged();
}

/** 取本面板发出的写请求（`InvokeModuleOp` + 指定模块方法）。 */
function writeOps(method: string) {
  return vi.mocked(sendCommand).mock.calls
    .map((call) => call[0] as Record<string, any>)
    .filter((command) => command && 'InvokeModuleOp' in command && command.InvokeModuleOp.method === method)
    .map((command) => command.InvokeModuleOp as { module: string; method: string; payload: any });
}

/** 构造一条模块回执（`ModuleInvokeResult` 的线形状）。 */
function writeResult(
  method: string,
  requestId: string,
  data: Record<string, unknown> | null,
  options: { ok?: boolean; error?: string } = {},
): void {
  consumeSessionWriteResult({
    ModuleInvokeResult: {
      module: MODULE_ID,
      method,
      ok: options.ok ?? true,
      data: data === null ? null : { team_id: 'EchoCode', request_id: requestId, ...data },
      error: options.error,
    },
  });
}

describe('WorkspacePanel 工作区会话', () => {
  beforeEach(() => {
    vi.mocked(sendCommand).mockClear();
    // 生产里 `sendCommand` 返回「是否发出去了」；组件据此区分"未连接"与"已发出"
    // （写通道靠它决定要不要挂 pending）。默认成功。
    vi.mocked(sendCommand).mockReturnValue(true);
    resetSessionWrites();
    state.activeRegion = null;
    seed([]);
  });

  it('没有本地数据时才请求会话列表（git 状态归边栏 Git 卡片，本面板不再请求）', async () => {
    // 空列表 = 确实没有数据 → 发请求
    seed([]);
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    const calls = vi.mocked(sendCommand).mock.calls.map((c) => c[0]);
    const list = calls.find(
      (c) => typeof c === 'object' && 'RequestWorkspaceSessions' in (c as object),
    ) as { RequestWorkspaceSessions: { team_id: string } };
    expect(list).toBeTruthy();
    expect(list.RequestWorkspaceSessions.team_id).toBe('EchoCode');
    // 2026-10 迁出：面板不再发 git 请求，也不再渲染 git 区块
    expect(
      calls.some((c) => typeof c === 'object' && 'RequestWorkspaceGitStatus' in (c as object)),
    ).toBe(false);
    expect(wrapper.text()).not.toContain('git 状态 ·');
    wrapper.unmount();
  });

  it('已有本 agent 的新鲜数据时**不**重发（否则会白挂一条"正在加载"）', async () => {
    // 背景：切换 agent 时 App.vue 已经拉过一次；打开面板再发一次只是把
    // LoadHint 点亮 —— 实测 3G 下有 6.8 秒的假加载，而内容早已在本地。
    seed([{ id: 'core', name: '框架', directories: ['/srv/core', '/srv/panel'] }]);
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    const calls = vi.mocked(sendCommand).mock.calls.map((c) => c[0]);
    expect(
      calls.some((c) => typeof c === 'object' && 'RequestWorkspaceSessions' in (c as object)),
    ).toBe(false);
    // 内容照常渲染（不因为跳过请求就空掉）
    expect(wrapper.text()).toContain('框架');
    wrapper.unmount();
  });

  it('本地数据属于别的 agent 时仍要重拉（陈旧快照不算数）', async () => {
    seed([{ id: 'core', name: '框架', directories: ['/srv/core'] }], null, 'Alice');
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    const calls = vi.mocked(sendCommand).mock.calls.map((c) => c[0]);
    expect(
      calls.some((c) => typeof c === 'object' && 'RequestWorkspaceSessions' in (c as object)),
    ).toBe(true);
    wrapper.unmount();
  });

  it('首屏无数据时先铺骨架卡，数据到达后原地换成真卡片', async () => {
    // 背景：此前只有一行 LoadHint，列表区仍是一片空白 —— 感知上"什么都没发生"。
    // 骨架先把卡片形状铺出来（3 张占位），数据到达后被真卡片替换。
    vi.useFakeTimers();
    try {
      seed([]);
      vi.mocked(sendCommand).mockClear();
      // 真正的登记发生在 sendPending 里，而本测试把 `connection` 整个 mock 掉了
      // ——这里直接调 pending 的 trackRequest 复现"请求在飞"的状态。
      trackRequest('workspace:sessions', { RequestWorkspaceSessions: { team_id: 'EchoCode' } });
      const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
      await nextTick();
      // 150ms 内不闪加载态（pending.ts::PENDING_VISIBLE_AFTER_MS）
      expect(wrapper.findAll('.ws-card--skeleton')).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(300);
      await nextTick();
      expect(wrapper.findAll('.ws-card--skeleton').length).toBe(3);

      // 数据到达：骨架消失、真卡片出现（同一份 DOM 不要同时有两种卡）
      seed([{ id: 'core', name: '框架', directories: ['/srv/core'] }]);
      await nextTick();
      expect(wrapper.findAll('.ws-card--skeleton')).toHaveLength(0);
      expect(wrapper.text()).toContain('框架');
      wrapper.unmount();
      releasePending('workspace:sessions');
    } finally {
      vi.useRealTimers();
    }
  });

  it('team 未选择（null）时不发任何命令', async () => {
    const wrapper = mount(WorkspacePanel, { props: { teamId: null } });
    await nextTick();
    expect(vi.mocked(sendCommand)).not.toHaveBeenCalled();
    wrapper.unmount();
  });

  it('新建：目录按行解析、空行剔除，命令带 team_id', async () => {
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    vi.mocked(sendCommand).mockClear();
    // 点「新建」
    const newBtn = wrapper.findAll('button').find((b) => b.text() === '新建');
    expect(newBtn).toBeTruthy();
    await newBtn!.trigger('click');
    await nextTick();
    await wrapper.find('.ws-input').setValue('EchoAgent 框架');
    await wrapper.find('.ws-textarea').setValue('/srv/core\n\n/srv/panel\n');
    const saveBtn = wrapper.findAll('button').find((b) => b.text() === '保存');
    await saveBtn!.trigger('click');
    const ops = writeOps(SAVE_SESSION_METHOD);
    expect(ops).toHaveLength(1);
    expect(ops[0].payload.team_id).toBe('EchoCode');
    expect(ops[0].payload.session.name).toBe('EchoAgent 框架');
    expect(ops[0].payload.session.directories).toEqual(['/srv/core', '/srv/panel']);
    // 每条写请求都必须带 request_id：回执靠它配对（没有它就只能等超时）。
    expect(typeof ops[0].payload.request_id).toBe('string');
    expect(ops[0].payload.request_id.length).toBeGreaterThan(8);
    wrapper.unmount();
  });

  it('新建成功：回执到达即关表单，不再有"操作超时"（2026-12 核心 bug）', async () => {
    // 背景：曾经新建会记成 `save:new`，靠「列表里有没有 id === 'new'」判成功；
    // 而 Core 生成的 id 是 `slugify(name)` —— 条件永远不成立，于是工作区建成了、
    // 卡片也出现了，8 秒后照样弹「操作超时，请检查连接后重试」。用户以为失败再点
    // 一次，就多出 `xxx-2`。
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    await wrapper.findAll('button').find((b) => b.text() === '新建')!.trigger('click');
    await nextTick();
    await wrapper.find('.ws-input').setValue('EchoAgent 框架');
    vi.mocked(sendCommand).mockClear();
    await wrapper.findAll('button').find((b) => b.text() === '保存')!.trigger('click');

    const op = writeOps(SAVE_SESSION_METHOD)[0];
    expect(op).toBeTruthy();
    const requestId = op.payload.request_id as string;
    // 还没回执：表单保持打开（不能靠"猜"提前关掉）
    expect(wrapper.find('.ws-form').exists()).toBe(true);

    writeResult(SAVE_SESSION_METHOD, requestId, {
      workspace_id: 'echoagent-框架',
      result: 'created',
      message: '已创建工作区「EchoAgent 框架」（echoagent-框架）',
      workspace: { id: 'echoagent-框架', name: 'EchoAgent 框架', directories: [] },
    });
    await nextTick();

    expect(wrapper.find('.ws-form').exists(), '回执成功应关闭表单').toBe(false);
    expect(wrapper.find('.ws-error').exists(), '成功不该出现红色错误').toBe(false);
    expect(wrapper.find('.ws-notice').text()).toContain('已创建工作区');
    wrapper.unmount();
  });

  it('新建被拒（result: rejected）：显示模块原话且保留表单内容', async () => {
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    await wrapper.findAll('button').find((b) => b.text() === '新建')!.trigger('click');
    await nextTick();
    await wrapper.find('.ws-input').setValue('框架');
    vi.mocked(sendCommand).mockClear();
    await wrapper.findAll('button').find((b) => b.text() === '保存')!.trigger('click');
    const requestId = writeOps(SAVE_SESSION_METHOD)[0].payload.request_id as string;

    // 业务拒绝（`ok:true` + `result:"rejected"`）：面板按失败展示模块原话。
    writeResult(SAVE_SESSION_METHOD, requestId, {
      workspace_id: null,
      result: 'rejected',
      message: '工作区目录最多 8 个',
      workspace: null,
    });
    await nextTick();

    expect(wrapper.find('.ws-error').text()).toContain('工作区目录最多 8 个');
    expect(wrapper.find('.ws-form').exists(), '失败不能关表单（内容要留着改）').toBe(true);
    expect((wrapper.find('.ws-input').element as HTMLInputElement).value).toBe('框架');
    wrapper.unmount();
  });

  it('编辑：无关广播不再被当成"保存成功"（2026-12 核心 bug）', async () => {
    // 背景：编辑的完成判定曾是「列表里有没有这个 id」——编辑目标本来就在列表里，
    // 于是别的窗口改别的工作区、点刷新、重连重拉，任何一次广播都会把表单关掉。
    seed([{ id: 'core', name: '框架', directories: ['/srv/core'] }]);
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    await wrapper.findAll('button').find((b) => b.text() === '编辑')!.trigger('click');
    await nextTick();
    await wrapper.find('.ws-input').setValue('框架 改');
    vi.mocked(sendCommand).mockClear();
    await wrapper.findAll('button').find((b) => b.text() === '保存')!.trigger('click');
    expect(writeOps(SAVE_SESSION_METHOD)).toHaveLength(1);

    // 无关广播：列表里多了一个别的工作区（本窗口的写还没回来）。
    seed([
      { id: 'core', name: '框架', directories: ['/srv/core'] },
      { id: 'other', name: '别的工作区', directories: ['/srv/other'] },
    ]);
    await nextTick();

    expect(wrapper.find('.ws-form').exists(), '表单必须还开着').toBe(true);
    expect((wrapper.find('.ws-input').element as HTMLInputElement).value).toBe('框架 改');
    wrapper.unmount();
  });

  it('激活/取消激活：已激活会话发出 id=null', async () => {
    seed([{ id: 'core', name: '框架', directories: [] }], 'core');
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    vi.mocked(sendCommand).mockClear();
    const deactivate = wrapper.findAll('button').find((b) => b.text() === '取消激活');
    expect(deactivate).toBeTruthy();
    await deactivate!.trigger('click');
    const calls = vi.mocked(sendCommand).mock.calls.map((c) => c[0]);
    const act = calls.find(
      (c) => typeof c === 'object' && 'ActivateWorkspaceSession' in (c as object),
    ) as { ActivateWorkspaceSession: { team_id: string; id: string | null } };
    expect(act).toBeTruthy();
    expect(act.ActivateWorkspaceSession.id).toBeNull();
    wrapper.unmount();
  });

  it('跨 team 的陈旧列表不渲染（freshness 校验）', async () => {
    seed([{ id: 'other', name: '别的会话', directories: [] }], null, 'self-coding');
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    expect(wrapper.text()).not.toContain('别的会话');
    wrapper.unmount();
  });
});

describe('WorkspacePanel JSON 导入 / 编辑（2026-11）', () => {
  beforeEach(() => {
    vi.mocked(sendCommand).mockClear();
    vi.mocked(sendCommand).mockReturnValue(true);
    resetSessionWrites();
    state.activeRegion = null;
    seed([]);
  });

  it('新建：粘贴 JSON 后直接点保存，自动应用并带上 conversations', async () => {
    // 背景：表单只有名称/描述/目录，落盘字段还有 conversations（含 api_profile）
    // 与 last_conversation。没有自动应用这一步，"贴了 JSON 直接点保存"会静默
    // 丢掉 JSON 里的内容——最容易踩的坑。
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    vi.mocked(sendCommand).mockClear();
    const newBtn = wrapper.findAll('button').find((b) => b.text() === '新建');
    await newBtn!.trigger('click');
    await nextTick();
    const saveBtn = wrapper.findAll('button').find((b) => b.text() === '保存');
    // 空表单（名称也空、JSON 也空）：不可保存
    expect(saveBtn!.attributes('disabled')).toBe('');

    await wrapper.find('.ws-json__input').setValue(JSON.stringify({
      name: '框架',
      directories: ['/srv/core', { path: '/srv/remote', node: 'gpu-box' }],
      conversations: [
        { id: 'main', name: '主对话', legacy: true },
        { id: 'review', name: '评审', api_profile: 'kimi' },
      ],
      last_conversation: 'review',
    }));
    // 名称留空（只在 JSON 里给）：贴了 JSON 就应可保存——否则"贴进去没生效"。
    expect(saveBtn!.attributes('disabled')).toBeUndefined();
    await saveBtn!.trigger('click');

    const ops = writeOps(SAVE_SESSION_METHOD);
    expect(ops).toHaveLength(1);
    const { session } = ops[0].payload as { session: WorkspaceSessionInfo };
    expect(session.name).toBe('框架');
    expect(session.directories).toEqual(['/srv/core', { path: '/srv/remote', node: 'gpu-box' }]);
    expect(session.conversations?.map((c) => c.id)).toEqual(['main', 'review']);
    expect(session.conversations?.[1].api_profile).toBe('kimi');
    expect(session.last_conversation).toBe('review');
    wrapper.unmount();
  });

  it('新建：数组 JSON = 批量导入，逐条提交', async () => {
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    vi.mocked(sendCommand).mockClear();
    await wrapper.findAll('button').find((b) => b.text() === '新建')!.trigger('click');
    await nextTick();
    await wrapper.find('.ws-json__input').setValue(JSON.stringify([
      { id: 'core', name: '框架', directories: ['/srv/core'] },
      { id: 'panel', name: '面板', directories: ['/srv/panel'] },
    ]));
    await wrapper.findAll('button').find((b) => b.text() === '保存')!.trigger('click');

    const ops = writeOps(SAVE_SESSION_METHOD);
    expect(ops.map((op) => op.payload.session.id)).toEqual(['core', 'panel']);
    // 逐条独立请求 → 逐条独立 request_id
    expect(new Set(ops.map((op) => op.payload.request_id)).size).toBe(2);
    // 回执全部到齐才算完成：先回一条，表单必须还开着。
    writeResult(SAVE_SESSION_METHOD, ops[0].payload.request_id, {
      workspace_id: 'core',
      result: 'created',
      message: '已创建工作区「框架」（core）',
      workspace: { id: 'core', name: '框架', directories: ['/srv/core'] },
    });
    await nextTick();
    expect(wrapper.find('.ws-form').exists(), '还有请求在飞时不能收尾').toBe(true);
    writeResult(SAVE_SESSION_METHOD, ops[1].payload.request_id, {
      workspace_id: 'panel',
      result: 'created',
      message: '已创建工作区「面板」（panel）',
      workspace: { id: 'panel', name: '面板', directories: ['/srv/panel'] },
    });
    await nextTick();
    // 批量导入后表单关闭、并留下中性提示（不是红色错误）
    expect(wrapper.find('.ws-form').exists()).toBe(false);
    expect(wrapper.find('.ws-notice').text()).toContain('2 个工作区');
    wrapper.unmount();
  });

  it('编辑：JSON 改描述生效；试图改 id 被拒绝且不发命令', async () => {
    seed([{
      id: 'core',
      name: '框架',
      description: '旧描述',
      directories: ['/srv/core'],
      conversations: [{ id: 'main', name: '主对话', legacy: true }],
    }]);
    const wrapper = mount(WorkspacePanel, { props: { teamId: 'EchoCode' } });
    await nextTick();
    await wrapper.findAll('button').find((b) => b.text() === '编辑')!.trigger('click');
    await nextTick();
    // 编辑段的初始文本 = 当前会话（含对话，表单里改不了这些）
    const initial = (wrapper.find('.ws-json__input').element as HTMLTextAreaElement).value;
    expect(initial).toContain('"main"');

    vi.mocked(sendCommand).mockClear();
    // 改 id → 拒绝
    await wrapper.find('.ws-json__input').setValue(JSON.stringify({
      id: 'renamed',
      name: '框架',
      directories: ['/srv/core'],
    }));
    await wrapper.findAll('button').find((b) => b.text() === '保存')!.trigger('click');
    expect(writeOps(SAVE_SESSION_METHOD), '被拒绝的 JSON 不该发写请求').toHaveLength(0);
    expect(wrapper.find('.ws-error').text()).toContain('不能修改工作区 id');

    // 只改描述 → 生效，且 id 保持原值
    await wrapper.find('.ws-json__input').setValue(JSON.stringify({
      name: '框架',
      description: '新描述',
      directories: ['/srv/core'],
    }));
    await wrapper.findAll('button').find((b) => b.text() === '保存')!.trigger('click');
    const ops = writeOps(SAVE_SESSION_METHOD);
    expect(ops).toHaveLength(1);
    expect(ops[0].payload.session.id).toBe('core');
    expect(ops[0].payload.session.description).toBe('新描述');
    wrapper.unmount();
  });
});
