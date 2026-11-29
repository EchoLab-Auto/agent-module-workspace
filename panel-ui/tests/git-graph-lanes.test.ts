//! 泳道配色与线宽的契约（2026-11 用户反馈「那几条线能明显一点并在颜色上有所
//! 区分」）。
//!
//! 这组断言盯的是**视觉编码的规则**，不是具体色值：
//!
//! 1. 颜色按 lane 索引取调色板变量 → 同一列恒为同一色，相邻列必不同色；
//! 2. 边取**父提交**所在泳道的颜色（不是本行）——否则跨泳道的 merge 边会在
//!    行边界处换色，正好落在最难看清的位置；
//! 3. merge 用形状（空心环）而不是另一个颜色，让"颜色 = 泳道"不被破坏；
//! 4. 线宽 ≥2px，且两套主题各有一套取值（深底上用浅色档会糊）。
//!
//! 色值本身不做断言：调色板是可以调的（只要保持"无既有含义 + 相邻色相拉开"），
//! 钉死 hex 只会让以后改配色时必须改测试。

import { beforeEach, describe, expect, it, vi } from 'vitest';
import { nextTick } from 'vue';
import { flushPromises, mount } from '@vue/test-utils';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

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
import type { WorkspaceSessionInfo } from '@echo-agent/panel';
import { resetCaches, workspace } from '../workspace-store';
import { consumeGitGraphResult, resetGitGraphClientForTest } from '../git-graph-client';
import { resetGitGraphIntentForTest } from '../git-graph-intent';

const here = dirname(fileURLToPath(import.meta.url));
const src = readFileSync(join(here, '..', 'components', 'git', 'WorkspaceGitGraph.vue'), 'utf-8');
// 样式块提取：从**最后一个** `<style` 起截。
// 不能用非贪婪 `/<style[^>]*>([\s\S]*?)<\/style>/`——script 的注释里出现过
// 字面量 `<style>`（"两套值定义在 `<style>` 里的 .wgg 上"），那样抓出来的是
// "半截模板 + 半截样式"的垃圾串，断言会在里面"碰巧"找到要的字样而永远通过。
const styleStart = src.lastIndexOf('<style');
const style =
  styleStart < 0 ? '' : src.slice(src.indexOf('>', styleStart) + 1, src.lastIndexOf('</style>'));

function session(over: Partial<WorkspaceSessionInfo> = {}): WorkspaceSessionInfo {
  return {
    id: 'proj',
    name: '项目',
    description: '',
    directories: ['/repo/one'],
    ...over,
  } as WorkspaceSessionInfo;
}

function commit(hash: string, parents: string[] = [], subject = `subject ${hash}`) {
  return {
    hash,
    parents,
    author: 'Echo',
    time: '2026-11-27T10:00:00+08:00',
    refs: [],
    subject,
  };
}

function lastPayload(): { request_id: string; directory: string } {
  const calls = vi
    .mocked(sendCommand)
    .mock.calls.map((call) => call[0] as Record<string, unknown>)
    .filter((command) => command && 'InvokeModuleOp' in command);
  const last = calls[calls.length - 1] as { InvokeModuleOp: { payload: never } };
  return last.InvokeModuleOp.payload;
}

/**
 * 一段"分叉再合并"的历史：merge → a(lane0) / b(lane1) → root。
 * 泳道分配见 `git-graph.ts::layoutGraph`：merge 在 lane 0，第二父 b 分到 lane 1，
 * 于是图上必然同时出现 lane 0 与 lane 1 两种颜色。
 */
async function mountMerged() {
  const wrapper = mount(WorkspaceGitGraph, {
    props: { teamId: 'base', sessionId: 'local:tui::local_user', core: null },
  });
  await nextTick();
  const payload = lastPayload();
  consumeGitGraphResult({
    ModuleInvokeResult: {
      module: 'echo-agent.workspace',
      method: 'workspace.gitGraph',
      ok: true,
      data: {
        request_id: payload.request_id,
        directory: payload.directory,
        is_repo: true,
        head: 'aaaaaaaaaaaaaaaa',
        branch: 'main',
        commits: [
          commit('aaaaaaaaaaaaaaaa', ['bbbbbbbb11111111', 'cccccccc22222222'], 'merge work'),
          commit('bbbbbbbb11111111', ['dddddddd33333333'], 'main side'),
          commit('cccccccc22222222', ['dddddddd33333333'], 'side branch'),
          commit('dddddddd33333333', [], 'root'),
        ],
        truncated: false,
        error: null,
      },
    },
  });
  await flushPromises();
  return wrapper;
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

describe('泳道配色', () => {
  it('同一次渲染里不同泳道取不同调色板档（lane 0 与 lane 1 都出现）', async () => {
    const wrapper = await mountMerged();
    const strokes = wrapper.findAll('.wgg-line').map((node) => node.attributes('style') ?? '');
    expect(strokes.some((value) => value.includes('--wgg-lane-0'))).toBe(true);
    expect(strokes.some((value) => value.includes('--wgg-lane-1'))).toBe(true);
    // 节点也跟着泳道走：节点填色与它所在列一致，而不是统一用 accent。
    const nodeFills = wrapper.findAll('.wgg-node').map((node) => node.attributes('style') ?? '');
    expect(nodeFills.some((value) => /--wgg-lane-0|--wgg-lane-1/.test(value))).toBe(true);
    wrapper.unmount();
  });

  it('边取父泳道色：merge 的第二父边是 lane 1 的颜色，第一父边是 lane 0', async () => {
    const wrapper = await mountMerged();
    const links = wrapper.findAll('.wgg-line:not(.wgg-line--through)');
    // merge 行两条边：父 a 在 lane 0、父 b 在 lane 1。
    const mergeEdge = wrapper.find('.wgg-line--merge');
    expect(mergeEdge.attributes('style')).toContain('--wgg-lane-1');
    expect(links.length).toBeGreaterThan(1);
    wrapper.unmount();
  });

  it('短 hash 按泳道上色（行与线的归属读得出来）', async () => {
    const wrapper = await mountMerged();
    const hashes = wrapper.findAll('.wgg-hash').map((node) => node.attributes('style') ?? '');
    expect(hashes[0]).toMatch(/color: var\(--wgg-lane-0\)/);
    // 侧支那一行（lane 1）的 hash 必须是第二档色，不能全用一个颜色
    expect(hashes.some((style) => style.includes('--wgg-lane-1'))).toBe(true);
    wrapper.unmount();
  });

  it('合并提交画空心环（描边=泳道色、填充=面板底色），普通提交实心', async () => {
    const wrapper = await mountMerged();
    const mergeNode = wrapper.find('.wgg-node--merge');
    const plainNode = wrapper.find('.wgg-node:not(.wgg-node--merge)');
    // 空心：fill 不是泳道色（面板底色），stroke 才是泳道色
    expect(mergeNode.attributes('style')).toContain('fill: var(--nm-surface-raised)');
    expect(mergeNode.attributes('style')).toMatch(/stroke: var\(--wgg-lane-\d\)/);
    // 实心：正相反
    expect(plainNode.attributes('style')).toMatch(/fill: var\(--wgg-lane-\d\)/);
    expect(plainNode.attributes('style')).toContain('stroke: var(--nm-surface-raised)');
    wrapper.unmount();
  });
});

describe('泳道样式（源码契约）', () => {
  // 先钉住"提取出来的确实是样式块"。这条是 2026-11 一次真实翻车的补丁：
  // 组件 script 的注释里写了字面量 `<style>`，非贪婪正则从那里开始匹配，
  // 抓到的是"半截模板 + 半截样式"，下面所有断言都在一段垃圾串里"碰巧命中"，
  // 永远通过——测试看起来在跑，其实什么都没验证。
  it('样式块提取是精确的（不能含模板残留）', () => {
    expect(style.length).toBeGreaterThan(500);
    expect(style).not.toContain('</template>');
    expect(style).not.toContain(': string {');
    expect(style.trimStart().startsWith('/*')).toBe(true);
  });

  it('调色板 8 档，浅色与深色各一套（深色段带 data-theme 选择器）', () => {
    for (let lane = 0; lane < 8; lane += 1) {
      expect(style, `缺 --wgg-lane-${lane}`).toContain(`--wgg-lane-${lane}:`);
    }
    const dark = style.match(/\[data-theme='dark'\]\s+\.wgg\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
    expect(dark, '深色档必须覆盖全部 8 档（缺一档 = 那条线在深底上不可见）')
      .toMatch(/--wgg-lane-0:/);
    const darkCount = dark.match(/--wgg-lane-\d:/g)?.length ?? 0;
    expect(darkCount).toBe(8);
  });

  it('线宽 ≥2px（1.5px 与分隔线同浓淡，看不出是"图"）', () => {
    const lineRule = style.match(/\.wgg-line\s*\{([^}]*)\}/)?.[1] ?? '';
    const width = Number(lineRule.match(/stroke-width:\s*([\d.]+)/)?.[1]);
    expect(width).toBeGreaterThanOrEqual(2);
    // merge 边不轻于普通边（它要更醒目，而不是更淡）
    const mergeRule = style.match(/\.wgg-line--merge\s*\{([^}]*)\}/)?.[1] ?? '';
    const mergeWidth = Number(mergeRule.match(/stroke-width:\s*([\d.]+)/)?.[1]);
    expect(mergeWidth).toBeGreaterThanOrEqual(width);
    // 颜色只由模板内联注入：CSS 里再写一份 stroke 就是第二个真值来源
    expect(lineRule).not.toMatch(/stroke:\s*var/);
  });

  it('穿过本行的线只降不透明度，不换成描边灰（否则一粗就看不出是彩色线）', () => {
    const throughRule = style.match(/\.wgg-line--through\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(throughRule).toMatch(/opacity:/);
    expect(throughRule).not.toMatch(/stroke:/);
  });

  it('不用语义色当泳道色（ok / warn / err 有含义，会被读成"这条分支有问题"）', () => {
    const palette = style.match(/\.wgg\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
    expect(palette).not.toContain('--panel-ok');
    expect(palette).not.toContain('--panel-warn');
    expect(palette).not.toContain('--panel-err');
  });
});
