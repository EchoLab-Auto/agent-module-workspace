//! 「提交图是覆盖面板，不是主区视图」的注册面契约（2026-11）。
//!
//! 用户明确要求「悬浮在中间主窗口展示，而不是成为右上角的一级菜单」。这条
//! 契约钉住两件事，防止回归时又把它挂回顶栏：
//!
//! 1. `overlays` 里有 `gitgraph`，且声明 `padded: false`（组件自带标题栏与
//!    唯一滚动区，外壳再加 18px 会让分隔线浮在中间）；
//! 2. `mainViews` 里**没有**它——一旦同时注册，顶栏会多出一个一级按钮。
//!
//! 读源码而不是 import `index.ts`：那个模块在被 import 时就调用
//! `registerPanelExtension`，一次性副作用（读 localStorage、装 watcher）在
//! 单测里既没必要也不隔离。注册面的形状是**字面量**，文本断言足够定位回归
//! （改成动态构造时这条会失败，那时再升级成运行时断言）。

import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const src = readFileSync(join(here, '..', 'index.ts'), 'utf-8');

describe('提交图的注册面', () => {
  it('登记为覆盖面板（overlays），带 padded: false', () => {
    const overlays = src.match(/overlays:\s*\[([\s\S]*?)\n\s*\],/)?.[1] ?? '';
    expect(overlays).toContain("id: 'gitgraph'");
    expect(overlays).toContain('WorkspaceGitGraph');
    expect(overlays).toMatch(/id:\s*'gitgraph'[^}]*padded:\s*false/);
  });

  it('不再登记为主区视图（否则顶栏会多一个一级按钮）', () => {
    expect(src).not.toMatch(/mainViews:\s*\[/);
  });

  it('没有 entries 入口：目录是必需参数，入口行打不开一个说得清内容的面板', () => {
    // 按「entries: 到 overlays: 之间」取片段：`entries` 的数组以 `}],` 收尾，
    // 用「`],` 结尾」去截会把后面的 overlays 一起吞进来（第一版就这么错了）。
    const start = src.indexOf('entries:');
    const end = src.indexOf('overlays:');
    expect(start).toBeGreaterThan(-1);
    expect(end).toBeGreaterThan(start);
    const entries = src.slice(start, end);
    expect(entries).not.toContain('gitgraph');
  });
});
