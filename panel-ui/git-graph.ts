//! 提交图的**纯函数层**：泳道布局、引用 chip 归类、相对时间。
//!
//! 为什么单独成文件：泳道算法是这张视图里唯一"算错了会画出断线"的部分，
//! 而它又完全不需要 DOM。抽出来之后，历史形状（线性 / 分叉 / 合并 / 侧支 /
//! 窗口截断）各有一条独立断言，组件只剩"把算好的坐标变成 SVG"。
//!
//! ## 布局输入的前提
//!
//! 模块回传的 `commits` 已按 `--date-order` **新 → 旧**排好（与 `git log` 的
//! 输出顺序一致），本层不再排序：提交图的价值就在于"父在子之后"的拓扑前提，
//! 面板侧重新排序只会把已经正确的顺序弄坏。
//!
//! ## 泳道算法的取舍
//!
//! 维护 `lanes`：每个槽位存"下一行还期待出现的提交 hash"（`null` = 空槽）。
//! 每处理一行：
//!
//! 1. 该提交若已在某个槽位里（上一行的某个父边指向它），占用那个槽位；
//!    否则取**第一个空槽**，没有就新增一槽。必须复用空槽——否则长历史里
//!    每个短分支都往后长一格，几百个提交后图会宽到没法看；
//! 2. 把该 hash 从**所有**槽位清掉：同一提交可能被多个孩子期待（合并收敛），
//!    本行就是它们汇合的地方，其余槽位当场释放；
//! 3. 第一父提交占回本行泳道（最直观：主线直下）；其余父提交先找"已经在
//!    等它的槽位"，否则找空槽。每条父边记一条 `links`，`merge` 标出非第一父。
//!
//! `through` 是"本行上下边界都被占用、且不是本行节点"的泳道：SVG 只要给它们
//! 画整行竖线，就接上了上一行与下一行。反过来，若某槽位在本行被释放（合并
//! 收敛），它不画竖线——线在本行终结于节点，这正是"汇合"的视觉表达。

/** 一条提交（与模块 `workspace.gitGraph` 回包里的字段一一对应）。 */
export interface GraphCommit {
  hash: string;
  parents: string[];
  author: string;
  /** RFC 3339；取不到时为 `null`（老 git / 异常对象）。 */
  time: string | null;
  /** 原始引用字符串，如 `HEAD -> main` / `origin/main` / `tag: v1.0`。 */
  refs: string[];
  subject: string;
}

/** 一行提交的布局结果。 */
export interface GraphRow {
  commit: GraphCommit;
  /** 本行节点的泳道。 */
  lane: number;
  /** 本行上下边界都被占用、且不是节点泳道的槽位（整行竖线）。 */
  through: number[];
  /**
   * 从本行节点向下连到父提交泳道的边。
   *
   * 单父且父仍在同一泳道时不记录：那是一条竖线，上一行与本行的泳道线本来
   * 就接上了，多画一条边只会重复描述同一根线。merge 的每条父边都记录，
   * 因为分叉点就在本行节点上，两条线都必须从节点出发。
   */
  links: { lane: number; merge: boolean }[];
}

/** 整张图的布局结果。 */
export interface GraphLayout {
  rows: GraphRow[];
  /** 需要画布的泳道数（=最大用到的槽位 + 1；空输入为 0）。 */
  laneCount: number;
}

/**
 * 把新→旧的提交序列排成泳道图。
 *
 * 复杂度 O(提交数 × 泳道数)：泳道数等于同时活跃的分支数，正常仓库个位数，
 * 不需要更复杂的区间树 / 平衡树。代价是极端形状（上千个长期并行分支）会
 * 变成 O(n²)，但那种仓库在面板里也读不动，不值得为它牺牲可读性。
 */
export function layoutGraph(commits: GraphCommit[]): GraphLayout {
  const rows: GraphRow[] = [];
  /** 槽位 → 下一行还期待的提交 hash（`null` = 空）。 */
  const lanes: (string | null)[] = [];
  let laneCount = 0;

  const laneOf = (hash: string): number => {
    for (let index = 0; index < lanes.length; index += 1) {
      if (lanes[index] === hash) return index;
    }
    return -1;
  };

  /** 第一个空槽；没有就追加一格。返回的槽位一定是空的。 */
  const freeLane = (): number => {
    for (let index = 0; index < lanes.length; index += 1) {
      if (lanes[index] === null) return index;
    }
    lanes.push(null);
    return lanes.length - 1;
  };

  for (const commit of commits) {
    // 本行处理前的占用：`through` 需要知道"上边界有没有线"。
    const before = lanes.slice();

    let lane = laneOf(commit.hash);
    if (lane < 0) lane = freeLane();

    // 合并收敛：本提交可能同时被多个孩子期待，所有槽位都在本行清空，
    // 只有本行节点占用的那个槽位会随后被第一父提交接走。
    for (let index = 0; index < lanes.length; index += 1) {
      if (lanes[index] === commit.hash) lanes[index] = null;
    }

    const links: { lane: number; merge: boolean }[] = [];
    const parents = commit.parents ?? [];
    // 同一个父提交在异常仓库里可能重复出现（手工构造的 commit）；重复记录
    // 会画出两条完全重合的边，还会白占一个槽位，所以按 hash 去重。
    const assigned = new Set<string>();
    for (let index = 0; index < parents.length; index += 1) {
      const parent = parents[index];
      if (!parent || assigned.has(parent)) continue;
      assigned.add(parent);

      let target = laneOf(parent);
      if (target < 0) {
        // 第一父占回本泳道；其余父（merge 的侧支）找空槽/新增。
        target = index === 0 ? lane : freeLane();
        lanes[target] = parent;
      }

      // 单父且仍在同一泳道 = 竖线，不需要额外的边；其余都要画（见 `links`）。
      if (parents.length > 1 || target !== lane) {
        links.push({ lane: target, merge: index > 0 });
      }
    }

    // 根提交（无父）之后本泳道保持空，供后续短分支复用。
    const through: number[] = [];
    for (let index = 0; index < lanes.length; index += 1) {
      if (index !== lane && before[index] != null && lanes[index] != null) through.push(index);
    }

    laneCount = Math.max(laneCount, lane + 1);
    for (const link of links) laneCount = Math.max(laneCount, link.lane + 1);
    for (const laneIndex of through) laneCount = Math.max(laneCount, laneIndex + 1);

    rows.push({ commit, lane, through, links });
  }

  return { rows, laneCount };
}

/** 短 hash（默认 7 位，与 `git log --oneline` 一致）。 */
export function shortHash(hash: string, len = 7): string {
  return hash.length <= len ? hash : hash.slice(0, len);
}

export type RefChipKind = 'head' | 'tag' | 'remote' | 'branch';

export interface RefChip {
  /** 展示文本（`HEAD -> main` 只留 `main`；`tag: v1` 只留 `v1`）。 */
  label: string;
  kind: RefChipKind;
}

/**
 * 把模块回传的原始引用串归类成 chip。
 *
 * 协议只传 `git log --decorate` 的原文，不在后端拆分：装饰串的格式由 git
 * 版本决定，而"哪种该高亮"是展示侧的决定。这里的判据刻意简单（含 `/` 即
 * 远端、`tag:` 前缀即标签），因为再复杂的推断（本地分支叫 `feature/x` 完全
 * 合法）需要读 refs 命名空间，而回包里没有那份信息。
 */
export function refChips(refs: string[]): RefChip[] {
  const chips: RefChip[] = [];
  for (const raw of refs ?? []) {
    const ref = raw.trim();
    if (!ref) continue;
    const head = /^HEAD\s*->\s*(.+)$/.exec(ref);
    if (head) {
      chips.push({ label: head[1].trim(), kind: 'head' });
      continue;
    }
    // detached HEAD：没有 `->`，但它仍然是"当前检出的东西"。
    if (ref === 'HEAD') {
      chips.push({ label: 'HEAD', kind: 'head' });
      continue;
    }
    const tag = /^tag:\s*(.+)$/i.exec(ref);
    if (tag) {
      chips.push({ label: tag[1].trim(), kind: 'tag' });
      continue;
    }
    if (ref.includes('/')) {
      chips.push({ label: ref, kind: 'remote' });
      continue;
    }
    chips.push({ label: ref, kind: 'branch' });
  }
  return chips;
}

/** 各时间量级的天/月/年秒数（只用于展示，不参与提交排序）。 */
const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
const MONTH = 30 * DAY;
const YEAR = 365 * DAY;

/**
 * 提交时间的相对说法（"3 分钟前" / "2 天前" / "刚刚"）。
 *
 * 无法解析的时间返回空串而不是"刚刚"：后者会把一条坏数据伪装成新鲜提交，
 * 用户会据此误判"这是刚提交的"。
 *
 * 与 `git-changes.ts::relativeTime` 同口径但**不合并**：那边的输入是 unix 秒
 * 且服务于工作区状态卡，这边是 RFC 3339 字符串；把两个入口塞进一个函数，
 * 下次改文案就会同时影响两处卡片，得不偿失。
 */
export function relativeCommitTime(iso: string | null, now: number = Date.now()): string {
  if (!iso) return '';
  const time = Date.parse(iso);
  if (!Number.isFinite(time)) return '';
  const delta = now - time;
  // 未来时间（时钟偏差）按"刚刚"处理：显示"-3 分钟前"只会让人怀疑数据。
  if (delta < MINUTE) return '刚刚';
  if (delta < HOUR) return `${Math.floor(delta / MINUTE)} 分钟前`;
  if (delta < DAY) return `${Math.floor(delta / HOUR)} 小时前`;
  if (delta < MONTH) return `${Math.floor(delta / DAY)} 天前`;
  if (delta < YEAR) return `${Math.floor(delta / MONTH)} 个月前`;
  return `${Math.floor(delta / YEAR)} 年前`;
}
