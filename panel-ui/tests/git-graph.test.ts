//! 提交图纯函数层的契约测试。
//!
//! 这里钉的是"历史形状 → 泳道坐标"的映射：线性历史一条竖线、合并行两条边、
//! 侧支占用空闲泳道并在父提交处收敛、窗口截断不崩、空槽必须复用（否则长历史
//! 的 laneCount 会单调增长）。这些断言不挂组件，改布局算法时能直接定位。

import { describe, expect, it } from 'vitest';
import {
  layoutGraph,
  refChips,
  relativeCommitTime,
  shortHash,
  type GraphCommit,
} from '../git-graph';

function commit(hash: string, parents: string[] = [], over: Partial<GraphCommit> = {}): GraphCommit {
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

describe('layoutGraph 泳道布局', () => {
  it('线性历史：单泳道、没有任何父边（竖线连续）', () => {
    const layout = layoutGraph([
      commit('c3', ['c2']),
      commit('c2', ['c1']),
      commit('c1'),
    ]);
    expect(layout.laneCount).toBe(1);
    expect(layout.rows.map((row) => row.lane)).toEqual([0, 0, 0]);
    // 单父且父仍在同一泳道 = 一条竖线，不需要额外的 links。
    expect(layout.rows.map((row) => row.links)).toEqual([[], [], []]);
    expect(layout.rows.map((row) => row.through)).toEqual([[], [], []]);
  });

  it('分叉再合并：merge 行两条父边（第一父直下、第二父拐到侧泳道）', () => {
    const layout = layoutGraph([
      commit('merge', ['a', 'b']),
      commit('a', ['root']),
      commit('b', ['root']),
      commit('root'),
    ]);
    expect(layout.laneCount).toBe(2);
    expect(layout.rows[0].lane).toBe(0);
    expect(layout.rows[0].links).toEqual([
      { lane: 0, merge: false },
      { lane: 1, merge: true },
    ]);
    // `a` 行：侧支 `b` 还在等，整行要画一条竖线接上下一行。
    expect(layout.rows[1].through).toEqual([1]);
    // `b` 行：父提交 `root` 已在主泳道等着它 → 收敛到 lane 0。
    expect(layout.rows[2].lane).toBe(1);
    expect(layout.rows[2].links).toEqual([{ lane: 0, merge: false }]);
    expect(layout.rows[2].through).toEqual([0]);
    // 根提交落在主泳道，侧泳道已释放。
    expect(layout.rows[3].lane).toBe(0);
    expect(layout.rows[3].through).toEqual([]);
  });

  it('侧支从中间提交分出：侧支占 lane 1，主线的中间行仍保持竖线', () => {
    const layout = layoutGraph([
      commit('main2', ['main1']),
      commit('side2', ['side1']),
      commit('main1', ['main0']),
      commit('side1', ['main0']),
      commit('main0'),
    ]);
    expect(layout.laneCount).toBe(2);
    expect(layout.rows.map((row) => row.lane)).toEqual([0, 1, 0, 1, 0]);
    // 侧支两条提交都在 lane 1；main1 行时上下边界都占用，整行画竖线。
    expect(layout.rows[2].through).toEqual([1]);
    // side1 的父提交是 main0（已在主泳道）→ 一条非 merge 的收敛边。
    expect(layout.rows[3].links).toEqual([{ lane: 0, merge: false }]);
  });

  it('父提交不在窗口内：不崩，泳道仍可渲染', () => {
    const layout = layoutGraph([
      commit('head', ['missing-parent']),
      commit('other', ['ghost-a', 'ghost-b']),
    ]);
    expect(layout.rows).toHaveLength(2);
    // head 的父提交不在窗口里：仍然占着 lane 0（下一行可能接上，也可能永远
    // 空等——这是窗口截断的正常代价，不能因此丢掉节点）。
    expect(layout.rows[0].lane).toBe(0);
    // `other` 的 hash 不在任何泳道（没有孩子指向它），只能另开一槽；它的两个
    // 父提交再各占一槽。三槽是这条"坏历史"的真实形状，重点是没崩、没串槽。
    expect(layout.rows[1].lane).toBe(1);
    expect(layout.rows[1].links).toEqual([
      { lane: 1, merge: false },
      { lane: 2, merge: true },
    ]);
    expect(layout.laneCount).toBe(3);
    expect(layout.rows.every((row) => Number.isInteger(row.lane))).toBe(true);
  });

  it('空输入：没有行、没有泳道', () => {
    expect(layoutGraph([])).toEqual({ rows: [], laneCount: 0 });
  });

  it('泳道槽位复用：六个短分支顺序出现，laneCount 恒为 2', () => {
    // b1 合并 m1/s1，m1 与 s1 都指向 b2；s1 行收敛后 lane 1 立刻释放，
    // 下一轮 b2 的侧支又用回 lane 1。若空槽不复用，六轮之后 laneCount 会是 7。
    const commits: GraphCommit[] = [];
    for (let index = 1; index <= 6; index += 1) {
      commits.push(commit(`b${index}`, [`m${index}`, `s${index}`]));
      commits.push(commit(`m${index}`, [`b${index + 1}`]));
      commits.push(commit(`s${index}`, [`b${index + 1}`]));
    }
    commits.push(commit('b7'));

    const layout = layoutGraph(commits);
    expect(layout.laneCount).toBe(2);
    for (const row of layout.rows) {
      expect(row.lane).toBeLessThan(2);
      for (const link of row.links) expect(link.lane).toBeLessThan(2);
      for (const lane of row.through) expect(lane).toBeLessThan(2);
    }
  });
});

describe('shortHash', () => {
  it('默认 7 位，短 hash 原样返回', () => {
    expect(shortHash('0123456789abcdef')).toBe('0123456');
    expect(shortHash('abc')).toBe('abc');
    expect(shortHash('0123456789', 4)).toBe('0123');
  });
});

describe('refChips 引用归类', () => {
  it('四种 kind：当前分支 / 标签 / 远端 / 本地分支', () => {
    expect(refChips(['HEAD -> main', 'tag: v1.0', 'origin/main', 'feature'])).toEqual([
      { label: 'main', kind: 'head' },
      { label: 'v1.0', kind: 'tag' },
      { label: 'origin/main', kind: 'remote' },
      { label: 'feature', kind: 'branch' },
    ]);
  });

  it('空白与重复分隔符被清理；detached HEAD 也算 head', () => {
    expect(refChips(['  HEAD ->   dev  ', 'tag:v2', 'HEAD', ''])).toEqual([
      { label: 'dev', kind: 'head' },
      { label: 'v2', kind: 'tag' },
      { label: 'HEAD', kind: 'head' },
    ]);
  });
});

describe('relativeCommitTime 相对时间', () => {
  const now = Date.parse('2026-11-27T12:00:00Z');

  it('分钟量级', () => {
    expect(relativeCommitTime('2026-11-27T11:57:00Z', now)).toBe('3 分钟前');
  });

  it('天量级', () => {
    expect(relativeCommitTime('2026-11-25T12:00:00Z', now)).toBe('2 天前');
  });

  it('刚刚 / 无法解析 / 空值', () => {
    expect(relativeCommitTime('2026-11-27T11:59:30Z', now)).toBe('刚刚');
    expect(relativeCommitTime('2026-11-27T12:00:30Z', now)).toBe('刚刚');
    expect(relativeCommitTime('not-a-time', now)).toBe('');
    expect(relativeCommitTime(null, now)).toBe('');
  });
});
