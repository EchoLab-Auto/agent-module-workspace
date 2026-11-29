<script setup lang="ts">
//! 提交图覆盖面板（`overlays: gitgraph`，悬浮在会话消息区之上）。
//!
//! ## 为什么是覆盖面板，而不是边栏卡 / 主区视图
//!
//! - **不是边栏卡**：泳道 + 分支标签 + 提交说明在 300px 宽度下每条 subject
//!   只剩三五个字，泳道也挤成一根。
//! - **不是主区视图**（2026-11 用户明确要求"悬浮在中间主窗口"）：看图是
//!   "扫一眼就关"的动作，而主区视图会被记成"我现在在做的事"——刷新后还停在
//!   提交图上、聊天被顶掉，那不是看历史该有的代价。
//!
//! 所以它是**覆盖面板**：几何等于消息区，外壳负责「点面板外 / Esc 关闭」，
//! 入口在 Git 状态卡的展开块里（目录是必需参数，只有卡知道用户在点哪个仓库）。
//!
//! ## 两条数据来源
//!
//! 1. **目录候选**来自工作区会话与 git 快照（`workspace.gitBySession`）：
//!    有快照就用里面 `is_repo` 的目录，没有就退回会话声明的目录。前者能让
//!    用户只看到真正的仓库，后者保证"还没拉过 git 状态"时也能进来看一眼。
//! 2. **提交数据**由本视图直接发 `workspace.gitGraph`（不经过 store）：
//!    只读、一次一屏，没有跨视图复用的价值。
//!
//! ## 失败永不白屏
//!
//! 目录级错误（"不是 git 仓库"/"跨机目录暂不支持提交图"）在 `ok:true` 的
//! `data.error` 里；请求级错误（超时 / 未连接 / 模块未挂载）走 reject。两条
//! 路径都落到同一块 `.wgg-error`，下面仍保留已有列表（"再取更多"失败时尤其
//! 重要：不能把用户已经看到的 120 条提交丢掉）。

import { computed, onBeforeUnmount, ref, watch } from 'vue';
import NeumorphismButton from '@echolab-auto/ui-frame/components/NeumorphismButton';
import { state } from '@echo-agent/panel';
import PanelIcon from '@echo-agent/panel/components/PanelIcon';
import type { WorkspaceGitInfo, WorkspaceSessionInfo } from '@echo-agent/panel';
import { basename, nodeOf, parentTail } from '../../git-changes';
import { gitSessionKey, workspace, workspaceRevision } from '../../workspace-store';
import { directoryToInput, parseWorkspaceChannelId } from '../../workspace';
import {
  layoutGraph,
  refChips,
  relativeCommitTime,
  shortHash,
  type GraphCommit,
  type GraphRow,
} from '../../git-graph';
import { requestGitGraph, type GitGraphResult } from '../../git-graph-client';
import { gitGraphIntentRevision, takeGitGraphIntent } from '../../git-graph-intent';

/**
 * 泳道间距与行高（px）。
 *
 * ## 为什么是 20 / 28（2026-11 实测后调的）
 *
 * 原来是 14 / 24。把真实渲染截成图逐像素量过：竖线的"实心"部分只有 2 CSS px
 * 宽，而整行宽 658px——它看起来就是一根头发丝。用户的反馈是"那几条线依旧不
 * 明显"，说明问题不在颜色（配色实测对比度 4.0:1 浅底 / 6.8:1 深底，够），
 * 而在**尺度**：线太细、泳道太挤、节点太小。
 *
 * 20px 间距是"两条 3px 线之间仍留 14px 空隙"的下限；28px 行高让每段竖线更
 * 长（视觉上更连续），同时一屏仍能放下 9 行左右。
 */
const LANE_WIDTH = 22;
const ROW_HEIGHT = 28;
/**
 * 图列左右留白（px）。
 *
 * 左侧 18：单泳道时线不贴着行的左边缘（贴边看起来像"行边框"而不是"一条线"）。
 * 右侧 8：线右边的余量，配合下面的底色与竖线，图列读起来是一条"轨道"。
 */
const GRAPH_INSET = 18;
const GRAPH_TAIL = 8;

/** 单次拉取条数：120 条约三屏，再往上滚时用"再取更多"追加。 */
const GRAPH_LIMIT = 120;

/**
 * 泳道调色板档数（CSS 里 `--wgg-lane-0` … `--wgg-lane-7`）。
 *
 * 8 档是"常见仓库够用"与"颜色仍能互相区分"的交点：正常仓库同时活跃的
 * 分支是个位数，超过 8 条时按 `lane % 8` 循环——那时相邻泳道仍不同色
 * （只有相隔 8 条的才会撞，而它们中间隔着 7 条别的线，不会看混）。
 */
const LANE_PALETTE = 8;

const props = defineProps<{
  teamId: string | null;
  /** **对话会话 id**（不是工作区 id）；工作区要从投影里解析。 */
  sessionId: string;
  core: string | null;
}>();

/** 一个可展示的目录（候选 chip）。 */
interface Candidate {
  directory: string;
  isRepo: boolean;
  branch: string | null;
  /** 快照里的 HEAD（`last_commit` 的短 hash）；完整 hash 由提交图回包补上。 */
  head: string | null;
}

/**
 * 当前工作区会话。
 *
 * 与 `index.ts::workspaceCard` 同一套解析：本窗口停在某个工作区通道就用它，
 * 否则退回全局激活工作区；人格必须对得上（`workspace` 是单槽投影，别人格的
 * 列表会覆盖它）。
 */
const workspaceSession = computed<WorkspaceSessionInfo | null>(() => {
  // 普通对象，不读版本号就不会随回包重算（见 workspace-store.ts 文件头）。
  void workspaceRevision.value;
  const scope = props.teamId ?? state.teams[0]?.id ?? null;
  if (workspace.teamId !== scope) return null;
  const own =
    parseWorkspaceChannelId(state.windowSessionId ?? props.sessionId ?? '')?.workspaceId ?? null;
  const target = own ?? workspace.active;
  if (!target) return null;
  return workspace.sessions.find((session) => session.id === target) ?? null;
});

/** `last_commit` 的线形状是 `<short-hash> <subject>`。 */
function headFromLastCommit(lastCommit: string | null | undefined): string | null {
  const text = (lastCommit ?? '').trim();
  if (!text) return null;
  const first = text.split(/\s+/)[0];
  return first || null;
}

function toCandidate(dir: WorkspaceGitInfo): Candidate {
  return {
    directory: dir.directory,
    isRepo: dir.is_repo,
    branch: dir.branch ?? null,
    head: headFromLastCommit(dir.last_commit),
  };
}

/**
 * 目录候选。
 *
 * 快照存在且里面至少有一个仓库时**只列仓库**：工作区里常有文档目录 / 构建
 * 产物目录，它们对提交图没有意义；没有快照（或快照全是非仓库）时退回会话
 * 声明的目录，否则用户点进来会看到"没有目录"，而其实是还没拉状态。
 */
const candidates = computed<Candidate[]>(() => {
  void workspaceRevision.value;
  const session = workspaceSession.value;
  if (!session) return [];
  const core = props.core ?? state.activeRegion ?? null;
  // 键的第二项是**工作区 id**（`session.id`），不是 props.sessionId（对话
  // 会话 id）；键含人格的原因见 `gitSessionKey`。
  const snapshot =
    workspace.gitBySession[gitSessionKey(core, props.teamId, session.id)] ??
    workspace.gitBySession[gitSessionKey(core, null, session.id)] ??
    null;
  const repos = (snapshot ?? []).filter((dir) => dir.is_repo);
  if (repos.length) return repos.map(toCandidate);

  const declared = session.directories ?? [];
  if (declared.length) {
    const seen = new Set<string>();
    const list: Candidate[] = [];
    for (const entry of declared) {
      const directory = directoryToInput(entry);
      if (!directory || seen.has(directory)) continue;
      seen.add(directory);
      const known = snapshot?.find((dir) => dir.directory === directory);
      list.push(
        known
          ? toCandidate(known)
          : { directory, isRepo: false, branch: null, head: null },
      );
    }
    if (list.length) return list;
  }
  return (snapshot ?? []).map(toCandidate);
});

/**
 * 从卡上带过来的目标目录（尚未落成 `selectedDirectory`）。
 *
 * 为什么允许"挂起"：从卡上点「图」时视图可能刚挂载、工作区投影还没到，
 * 此时候选列表是空的。直接丢弃意图会让用户回到第一个目录，看起来像点错了。
 */
const pendingIntent = ref<string | null>(null);
const selectedDirectory = ref('');

/** 意图命中候选就选中；否则挂起等候选到达。 */
function adoptIntent(list: Candidate[], intent: string | null): boolean {
  if (!intent) return false;
  if (!list.some((candidate) => candidate.directory === intent)) {
    pendingIntent.value = intent;
    return false;
  }
  selectedDirectory.value = intent;
  pendingIntent.value = null;
  return true;
}

// setup 阶段先取一次：常见路径是「卡上点图 → 壳切视图 → 本组件挂载」，
// 意图就在这一刻被消费。
const initialIntent = takeGitGraphIntent();
if (!adoptIntent(candidates.value, initialIntent)) {
  selectedDirectory.value = candidates.value[0]?.directory ?? '';
}

// 已经停在提交图视图、又去点另一张卡的「图」：`setMainView` 切到同一个 id
// 不会重建组件，只能靠意图版本号再取一次。
watch(gitGraphIntentRevision, () => {
  const intent = takeGitGraphIntent();
  if (intent) adoptIntent(candidates.value, intent);
});

// 候选集变化（工作区回包晚到 / git 快照到达 / 目录被改）：挂起的意图优先，
// 否则保证当前选中项仍然存在。
watch(candidates, (list) => {
  if (!list.length) {
    selectedDirectory.value = '';
    return;
  }
  if (pendingIntent.value && adoptIntent(list, pendingIntent.value)) return;
  if (!list.some((candidate) => candidate.directory === selectedDirectory.value)) {
    selectedDirectory.value = list[0].directory;
  }
});

const result = ref<GitGraphResult | null>(null);
const commits = ref<GraphCommit[]>([]);
const loading = ref(false);
const error = ref<string | null>(null);
const timedOut = ref(false);
const expandedHash = ref<string | null>(null);
const copiedHash = ref<string | null>(null);

/** 请求代数：切换目录后迟到的旧回包不得覆盖新目录的图。 */
let loadSeq = 0;
let copyTimer: ReturnType<typeof setTimeout> | undefined;

function clearView(): void {
  loadSeq += 1;
  result.value = null;
  commits.value = [];
  error.value = null;
  loading.value = false;
  timedOut.value = false;
  expandedHash.value = null;
}

/**
 * 拉一次提交图。
 *
 * `append` 用于「再取更多」：`skip` = 已取条数，回包追加而不是替换。追加失败
 * 时**保留已有列表**（见文件头：失败不能把用户已经看到的内容吞掉）。
 */
async function load(directory: string, append: boolean): Promise<void> {
  const session = workspaceSession.value;
  if (!session || !directory) return;

  const sequence = (loadSeq += 1);
  loading.value = true;
  error.value = null;
  timedOut.value = false;
  // 换目录时先清空（旧目录的图挂在新目录下会误读）；同一目录刷新则保留旧图，
  // 避免短暂白屏 + 布局跳动。
  if (!append && result.value?.directory !== directory) {
    result.value = null;
    commits.value = [];
    expandedHash.value = null;
  }

  try {
    const response = await requestGitGraph({
      teamId: props.teamId,
      sessionId: session.id,
      directory,
      limit: GRAPH_LIMIT,
      ...(append ? { skip: commits.value.length } : {}),
      core: props.core ?? state.activeRegion ?? null,
    });
    if (sequence !== loadSeq) return;
    const previous = append ? commits.value : [];
    const seen = new Set(previous.map((commit) => commit.hash));
    commits.value = [
      ...previous,
      ...response.commits.filter((commit) => !seen.has(commit.hash)),
    ];
    result.value = response;
    if (response.error) error.value = response.error;
  } catch (cause) {
    if (sequence !== loadSeq) return;
    const message = cause instanceof Error ? cause.message : String(cause);
    error.value = message;
    timedOut.value = message.includes('超时');
  } finally {
    if (sequence === loadSeq) loading.value = false;
  }
}

// 会话或目录变化 → 重新拉。`immediate` 覆盖"挂载即拉取"。
watch(
  [() => workspaceSession.value?.id ?? '', selectedDirectory],
  ([sessionId, directory]) => {
    if (!sessionId || !directory) {
      clearView();
      return;
    }
    void load(directory, false);
  },
  { immediate: true },
);

function selectDirectory(directory: string): void {
  selectedDirectory.value = directory;
}

function refresh(): void {
  void load(selectedDirectory.value, false);
}

function loadMore(): void {
  if (loading.value || !result.value?.truncated) return;
  void load(selectedDirectory.value, true);
}

/** 候选 chip 上显示的分支：当前目录用回包的新值，其余用快照值。 */
function branchOf(candidate: Candidate): string | null {
  if (candidate.directory === selectedDirectory.value) {
    return result.value?.branch ?? candidate.branch;
  }
  return candidate.branch;
}

function headOf(candidate: Candidate): string | null {
  if (candidate.directory === selectedDirectory.value) {
    return result.value?.head ?? candidate.head;
  }
  return candidate.head;
}

const layout = computed(() => layoutGraph(commits.value));
const graphWidth = computed(
  () => GRAPH_INSET + Math.max(1, layout.value.laneCount) * LANE_WIDTH + GRAPH_TAIL,
);

/**
 * 一条可绘制的线（竖线 / 父边曲线）。
 *
 * 归一成"线段表"而不是在模板里写三遍 `<line>` / `<path>`：每条线要画**两遍**
 * （先一遍宽一点的底色描边，再一遍彩色），三份元素 × 两遍就是六处重复，改一
 * 个坐标要同步六处。线段表让"画什么"与"画几遍"分开。
 */
interface Segment {
  /** SVG path（竖线也写成 path，渲染只需一种元素）。 */
  d: string;
  /** 这条线属于哪个泳道（决定颜色）。 */
  lane: number;
  /** 穿过本行的其他分支（不参与本行节点，画得淡一点）。 */
  through: boolean;
  /** 合并产生的非第一父边（加粗）。 */
  merge: boolean;
}

interface RenderRow {
  row: GraphRow;
  /** 本行节点上方有没有线：没有（分支刚起步）就不画顶到节点的那一小段。 */
  topLine: boolean;
  /** 本行要画的所有线（顺序无关：同一批一起画）。 */
  segments: Segment[];
}

/**
 * 重放一遍"每行处理后的占用"，算出每行上边界。
 *
 * `GraphRow` 只暴露本行自己的 `through` / `links`，没有"上一行留下哪些线"。
 * 在组件里重放这几行比给纯函数层加一个仅渲染用的字段更划算——纯函数层的
 * 契约保持最小，这段重放也只依赖公开字段：
 *
 *   下一行占用 = 本行 through ∪ 所有父边目标 ∪ （父仍在本泳道时的本泳道）
 *
 * 其余上边界占用不会出现在下一行：它们要么是本行节点（被消费），要么在合并
 * 收敛时被释放。
 */
const renderRows = computed<RenderRow[]>(() => {
  const top = new Set<number>();
  return layout.value.rows.map((row) => {
    const segments: Segment[] = [];
    // ① 穿过本行的其他分支：整行竖线，把上一行与下一行接上
    for (const lane of row.through) {
      segments.push({ d: verticalPath(lane), lane, through: true, merge: false });
    }
    // ② 节点上方半段（分支刚起步时不画，避免悬空短线）
    const topLine = top.has(row.lane);
    if (topLine) {
      segments.push({
        d: `M ${laneX(row.lane)} 0 L ${laneX(row.lane)} ${ROW_HEIGHT / 2}`,
        lane: row.lane,
        through: false,
        merge: false,
      });
    }
    // ③ 父边
    for (const link of row.links) {
      segments.push({
        d: linkPath(row, link),
        lane: link.lane,
        through: false,
        merge: link.merge,
      });
    }

    const next = new Set<number>(row.through);
    for (const link of row.links) next.add(link.lane);
    if (
      (row.commit.parents ?? []).length > 0 &&
      !row.links.some((link) => link.lane === row.lane)
    ) {
      next.add(row.lane);
    }
    top.clear();
    for (const lane of next) top.add(lane);
    return { row, topLine, segments };
  });
});

/** 整行竖线（穿过本行的泳道）。 */
function verticalPath(lane: number): string {
  const x = laneX(lane);
  return `M ${x} 0 L ${x} ${ROW_HEIGHT}`;
}

/** 泳道中心 x 坐标（SVG 的 viewBox 与行同高）。 */
function laneX(lane: number): number {
  return GRAPH_INSET + lane * LANE_WIDTH + LANE_WIDTH / 2;
}

/**
 * 泳道颜色（按**几何位置**取色，不按分支名、也不用语义色）。
 *
 * ## 为什么按 lane 而不是按分支名
 *
 * 分支名会变、会重名，而且一条泳道在不同行可能对应不同分支（就是同一条线）。
 * lane 是纯几何量：同一列从上到下恒为同一个颜色，读者才能"顺着一条线看下去"。
 *
 * ## 为什么不用 `--panel-ok / --panel-warn / --panel-err`
 *
 * 那三个是有含义的（成功 / 警告 / 错误）。拿它们当"第 3 条泳道"，用户会以为
 * 那条分支有问题——这是把语义通道借给了纯几何用途。调色板刻意选一组**没有
 * 既有含义**的分类色（蓝 / 橙 / 青 / 紫 / 品红 / 橄榄 / 深青 / 琥珀），并且
 * 相邻档位色相拉开最远，因为同时出现的泳道通常只有 2-4 条。
 *
 * ## 双主题
 *
 * 浅底需要深一些的取值、深底需要亮一些（否则线在背景里糊成一片）。两套值
 * 定义在 `<style>` 里的 `.wgg` 与 `[data-theme='dark'] .wgg` 上，这里只引用
 * 变量——组件不判断主题（判断了就会在主题切换的瞬间用错色）。
 */
function laneColor(lane: number): string {
  return `var(--wgg-lane-${lane % LANE_PALETTE})`;
}

/**
 * 节点描边 / 填充：颜色只表「属于哪条泳道」，**合并提交用形状表达**（空心环）。
 *
 * 此前所有节点都是 accent 色、merge 用 warn 色：两个问题——泳道色一上，
 * 节点若不跟着泳道走就和自己的线脱节；而 merge 若继续占用一个独立颜色，
 * "颜色 = 泳道"这条规则就破了。拆成两条正交的视觉通道后：颜色回答"哪条线"，
 * 填充模式回答"是不是合并点"，谁也不挤谁。
 */
function nodeStyle(row: GraphRow): Record<string, string> {
  const color = laneColor(row.lane);
  const merge = (row.commit.parents ?? []).length > 1;
  return {
    fill: merge ? 'var(--nm-surface-raised)' : color,
    stroke: merge ? color : 'var(--nm-surface-raised)',
  };
}

/** 父边：同一泳道是竖线，换泳道用一段三次曲线（拐点更接近 git 的习惯画法）。 */
function linkPath(row: GraphRow, link: { lane: number }): string {
  const x1 = laneX(row.lane);
  const x2 = laneX(link.lane);
  if (x1 === x2) return `M ${x1} ${ROW_HEIGHT / 2} L ${x2} ${ROW_HEIGHT}`;
  return (
    `M ${x1} ${ROW_HEIGHT / 2} C ${x1} ${ROW_HEIGHT * 0.75}, ` +
    `${x2} ${ROW_HEIGHT * 0.75}, ${x2} ${ROW_HEIGHT}`
  );
}

function chipsOf(row: GraphRow) {
  return refChips(row.commit.refs);
}

function subjectOf(row: GraphRow): string {
  return row.commit.subject || '（无提交说明）';
}

function authorOf(row: GraphRow): string {
  return row.commit.author || '未知作者';
}

function relativeOf(row: GraphRow): string {
  return relativeCommitTime(row.commit.time);
}

/** 绝对时间：用本地时区展示（提交图是给人对照"什么时候"的，不是审计日志）。 */
function absoluteTime(iso: string | null): string {
  if (!iso) return '时间未知';
  const time = Date.parse(iso);
  if (!Number.isFinite(time)) return iso;
  const date = new Date(time);
  const pad = (value: number): string => String(value).padStart(2, '0');
  return (
    `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ` +
    `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`
  );
}

function toggleRow(hash: string): void {
  expandedHash.value = expandedHash.value === hash ? null : hash;
  if (expandedHash.value !== hash) copiedHash.value = null;
}

/** 通用键盘等价物：行 / chip / 复制都用 Enter / Space。 */
function activate(event: KeyboardEvent, run: () => void): void {
  if (event.key !== 'Enter' && event.key !== ' ') return;
  event.preventDefault();
  event.stopPropagation();
  run();
}

function onRowKey(event: KeyboardEvent, hash: string): void {
  activate(event, () => toggleRow(hash));
}

function onDirKey(event: KeyboardEvent, directory: string): void {
  activate(event, () => selectDirectory(directory));
}

function onRefreshKey(event: KeyboardEvent): void {
  if (loading.value) return;
  activate(event, refresh);
}

function onMoreKey(event: KeyboardEvent): void {
  activate(event, loadMore);
}

function onCopyKey(event: KeyboardEvent, hash: string): void {
  activate(event, () => void copyHash(hash));
}

/**
 * 复制完整 hash。
 *
 * 剪贴板 API 在非安全上下文 / 权限被拒时不可用：静默失败即可，hash 本身
 * 是可选中文本，用户仍能手动复制。不弹 toast 是因为这个动作不值得打断阅读。
 */
async function copyHash(hash: string): Promise<void> {
  const clipboard = navigator.clipboard;
  if (!clipboard || typeof clipboard.writeText !== 'function') return;
  try {
    await clipboard.writeText(hash);
    copiedHash.value = hash;
    if (copyTimer) clearTimeout(copyTimer);
    copyTimer = setTimeout(() => {
      copiedHash.value = null;
    }, 1500);
  } catch {
    // 静默：见上。
  }
}

const emptyText = computed(() => {
  if (result.value && !result.value.isRepo) return '不是 git 仓库';
  return '该仓库还没有提交';
});

/** 同名目录（多仓库常有两个 `source`）用父目录末段消歧。 */
const duplicateNames = computed(() => {
  const counts = new Map<string, number>();
  for (const candidate of candidates.value) {
    const name = basename(candidate.directory);
    counts.set(name, (counts.get(name) ?? 0) + 1);
  }
  return new Set([...counts].filter(([, count]) => count > 1).map(([name]) => name));
});

function dirLabel(directory: string): string {
  const name = basename(directory);
  return duplicateNames.value.has(name) ? `${name} / ${parentTail(directory)}` : name;
}

onBeforeUnmount(() => {
  // 让迟到的回包失效，并清掉复制提示的计时器（组件没了再 setState 没有意义）。
  loadSeq += 1;
  if (copyTimer) clearTimeout(copyTimer);
});
</script>

<template>
  <div class="wgg">
    <p v-if="!workspaceSession" class="wgg-empty">当前没有激活的工作区会话</p>
    <p v-else-if="!candidates.length" class="wgg-empty">（该工作区没有目录）</p>

    <template v-else>
      <div class="wgg-head">
        <div class="wgg-dirs">
          <span
            v-for="candidate in candidates"
            :key="candidate.directory"
            class="wgg-dir"
            :class="{ 'wgg-dir--active': candidate.directory === selectedDirectory }"
            role="button"
            tabindex="0"
            :title="candidate.directory"
            :aria-pressed="candidate.directory === selectedDirectory"
            @click="selectDirectory(candidate.directory)"
            @keydown="onDirKey($event, candidate.directory)"
          >
            <span class="wgg-dir__name">{{ dirLabel(candidate.directory) }}</span>
            <span v-if="branchOf(candidate)" class="wgg-dir__branch">⑂ {{ branchOf(candidate) }}</span>
            <span v-if="headOf(candidate)" class="wgg-dir__head" :title="headOf(candidate) ?? ''">
              {{ shortHash(headOf(candidate) as string) }}
            </span>
            <span v-if="nodeOf(candidate.directory)" class="wgg-dir__node">
              {{ nodeOf(candidate.directory) }}
            </span>
          </span>
        </div>
        <div class="wgg-actions">
          <span
            v-if="result?.truncated"
            class="wgg-more"
            :class="{ 'wgg-more--busy': loading }"
            role="button"
            tabindex="0"
            :aria-disabled="loading ? 'true' : undefined"
            title="继续拉取更老的提交（追加到当前列表）"
            @click.stop="loadMore"
            @keydown.stop="onMoreKey"
          >
            {{ loading ? '读取中…' : '再取更多' }}
          </span>
          <NeumorphismButton
            :size="26"
            variant="ghost"
            shape="square"
            :loading="loading"
            :disabled="loading || !selectedDirectory"
            :aria-label="loading ? '正在读取提交图' : '刷新提交图'"
            :title="loading ? '正在读取…' : '重新读取当前目录的提交图'"
            @click="refresh"
            @keydown="onRefreshKey"
          >
            <PanelIcon name="refresh" size="sm" />
          </NeumorphismButton>
        </div>
      </div>

      <div v-if="error" class="wgg-error">
        <span class="wgg-error__text">{{ error }}</span>
        <span
          class="wgg-retry"
          role="button"
          tabindex="0"
          title="重新请求当前目录"
          @click="refresh"
          @keydown="onRefreshKey"
        >重试</span>
      </div>

      <p v-if="loading && !commits.length" class="wgg-loading">
        {{ timedOut ? '读取超时，可点重试' : '读取中…' }}
      </p>
      <p v-else-if="!commits.length && !error" class="wgg-empty">{{ emptyText }}</p>

      <div v-if="commits.length" class="wgg-list">
        <template v-for="item in renderRows" :key="item.row.commit.hash">
          <div
            class="wgg-row"
            :class="{ 'wgg-row--expanded': expandedHash === item.row.commit.hash }"
            role="button"
            tabindex="0"
            :aria-expanded="expandedHash === item.row.commit.hash"
            :title="`${item.row.commit.hash}\n${subjectOf(item.row)}`"
            @click="toggleRow(item.row.commit.hash)"
            @keydown="onRowKey($event, item.row.commit.hash)"
          >
            <svg
              class="wgg-graph"
              :width="graphWidth"
              :height="ROW_HEIGHT"
              :viewBox="`0 0 ${graphWidth} ${ROW_HEIGHT}`"
              aria-hidden="true"
            >
              <!-- 第一遍：底色描边（"套框"）。线从本行画到父行会跨过别的线，
                   没有这层时两条同深度的线相交就糊成一坨；有了它，每条线都
                   像地图上的道路一样带一圈自己的底色，压在谁上面都读得清。
                   它也顺手把线从玻璃底上"抬"起来——玻璃是半透明的，纯色线
                   直接压上去会跟着背景一起发灰。 -->
              <g class="wgg-casing">
                <path
                  v-for="(segment, index) in item.segments"
                  :key="`casing-${index}`"
                  class="wgg-casing__path"
                  :d="segment.d"
                />
              </g>
              <!-- 第二遍：彩色线。颜色取 `segment.lane`（= 这条线属于哪一列）。 -->
              <g>
                <path
                  v-for="(segment, index) in item.segments"
                  :key="`line-${index}`"
                  class="wgg-line"
                  :class="{
                    'wgg-line--through': segment.through,
                    'wgg-line--merge': segment.merge,
                  }"
                  :d="segment.d"
                  :style="{ stroke: laneColor(segment.lane) }"
                />
              </g>
              <circle
                class="wgg-node"
                :class="{ 'wgg-node--merge': item.row.commit.parents.length > 1 }"
                :cx="laneX(item.row.lane)"
                :cy="ROW_HEIGHT / 2"
                :r="item.row.commit.parents.length > 1 ? 7 : 5.5"
                :style="nodeStyle(item.row)"
              />
            </svg>

            <div class="wgg-main">
              <!-- 短 hash 也按泳道上色：3px 的线在 1000px 宽的行里再粗也有限，
                   而 11px 的等宽字是这一行里唯一能承载"颜色"的大号元素。让 hash
                   与它所在的线同色，读者看一眼就知道"这一行属于哪条线"。 -->
              <span class="wgg-hash" :style="{ color: laneColor(item.row.lane) }">{{
                shortHash(item.row.commit.hash)
              }}</span>
              <span
                v-for="chip in chipsOf(item.row)"
                :key="`${chip.kind}-${chip.label}`"
                class="wgg-chip"
                :class="`wgg-chip--${chip.kind}`"
                :title="chip.kind === 'head' ? '当前检出的分支' : undefined"
              >{{ chip.label }}</span>
              <span class="wgg-subject" :title="item.row.commit.subject">
                {{ subjectOf(item.row) }}
              </span>
              <span class="wgg-meta">
                {{ authorOf(item.row) }}
                <template v-if="relativeOf(item.row)"> · {{ relativeOf(item.row) }}</template>
              </span>
            </div>
          </div>

          <!-- 点行展开：完整 hash（可点复制）/ 作者 / 绝对时间 / 父提交数 -->
          <div v-if="expandedHash === item.row.commit.hash" class="wgg-detail">
            <span
              class="wgg-detail__hash"
              role="button"
              tabindex="0"
              title="点击复制完整 hash"
              @click.stop="copyHash(item.row.commit.hash)"
              @keydown.stop="onCopyKey($event, item.row.commit.hash)"
            >{{ item.row.commit.hash }}</span>
            <span class="wgg-detail__author">{{ authorOf(item.row) }}</span>
            <span class="wgg-detail__time" :title="item.row.commit.time ?? ''">
              {{ absoluteTime(item.row.commit.time) }}
            </span>
            <span class="wgg-detail__parents">父提交 {{ item.row.commit.parents.length }} 个</span>
            <span v-if="copiedHash === item.row.commit.hash" class="wgg-detail__copied">已复制</span>
          </div>
        </template>
        <p v-if="loading" class="wgg-loading wgg-loading--append">读取中…</p>
      </div>
    </template>
  </div>
</template>

<style scoped>
/* 主区视图：占满可用高度，列表是唯一滚动区（头部目录 chip 不随滚动消失） */
/* 泳道调色板（8 档循环，见 script 里的 `laneColor`）。
 *
 * 两条硬约束：
 * 1. **不用语义色**（`--panel-ok/warn/err`）：那三个有含义，拿来当"第 3 条
 *    泳道"会被读成"这条分支有问题"。这里是一组无既有含义的分类色。
 * 2. **相邻档位色相拉开**：同时出现的泳道通常只有 2-4 条，最需要区分的是
 *    相邻两列，而不是"全部 8 个颜色两两可辨"。
 *
 * 对比度（实测，图形元素的 UI 下限是 3:1）：浅色档在面板浅底 #eef0f3 上
 * 3.3~6.6:1、纯白上 3.7~7.6:1；深色档在 #1c1c1c 上 6.3~11:1、在凸起卡片
 * #242424 上 5.7~10:1。取值刻意避开纯饱和红/绿——它们与 git 语境里的
 * "失败/通过"暗示撞车；也刻意不用 accent（lime）——那是"当前选中"的语义。
 */
.wgg {
  --wgg-lane-0: #2563eb; /* 蓝 */
  --wgg-lane-1: #c2410c; /* 橙 */
  --wgg-lane-2: #0d9488; /* 青绿 */
  --wgg-lane-3: #7c3aed; /* 紫 */
  --wgg-lane-4: #c026d3; /* 品红 */
  --wgg-lane-5: #4d7c0f; /* 橄榄 */
  --wgg-lane-6: #475569; /* 石板灰 */
  --wgg-lane-7: #a16207; /* 琥珀 */
  display: flex;
  flex-direction: column;
  /* 两套父容器都要撑满：覆盖面板的 body 是 flex column（`flex: 1` 生效），
     而独立的块级容器需要 `height: 100%`。同时给不会冲突——flex 项上
     `height: 100%` 只是被 `flex-basis` 覆盖。 */
  flex: 1;
  height: 100%;
  min-height: 0;
  font-size: 12px;
  color: var(--nm-text-primary);
}
/* 深色档：同一组色相提高明度（深底上原值糊成一片）。选择器带 data-theme——
   组件不判断主题，只是让两套取值各自生效（切主题时浏览器直接换变量）。 */
[data-theme='dark'] .wgg {
  --wgg-lane-0: #60a5fa;
  --wgg-lane-1: #fb923c;
  --wgg-lane-2: #2dd4bf;
  --wgg-lane-3: #a78bfa;
  --wgg-lane-4: #e879f9;
  --wgg-lane-5: #a3e635;
  --wgg-lane-6: #94a3b8;
  --wgg-lane-7: #fbbf24;
}

.wgg-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
  padding: 8px 12px;
  border-bottom: 1px solid var(--nm-border-subtle);
}

.wgg-dirs {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
  min-width: 0;
}

/* 目录 chip：未选中是描边，选中才用 accent——一排里只能有一个"当前" */
.wgg-dir {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  max-width: 320px;
  padding: 2px 8px;
  border: 1px solid var(--nm-border-color);
  border-radius: 999px;
  font-size: 11px;
  color: var(--nm-text-secondary);
  cursor: pointer;
  min-width: 0;
}
.wgg-dir:hover {
  background: var(--panel-hover);
}
.wgg-dir:focus-visible {
  outline: 1px solid var(--panel-accent);
  outline-offset: 1px;
}
.wgg-dir--active {
  border-color: var(--panel-accent);
  background: var(--panel-accent-soft);
  color: var(--panel-accent);
}
.wgg-dir__name {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-weight: 600;
}
.wgg-dir__branch {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.wgg-dir__head {
  font-family: var(--nm-font-mono);
  font-size: 10px;
  opacity: 0.8;
}
.wgg-dir__node {
  font-size: 10px;
  opacity: 0.7;
}

.wgg-actions {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  margin-left: auto;
}

/* 「再取更多」：文字按钮，忙时只换文案（与刷新钮的转圈是同一件事） */
.wgg-more {
  padding: 2px 8px;
  border-radius: 7px;
  font-size: 11px;
  color: var(--panel-accent);
  background: var(--panel-accent-soft);
  cursor: pointer;
  white-space: nowrap;
}
.wgg-more:hover {
  background: var(--panel-hover);
}
.wgg-more:focus-visible {
  outline: 1px solid var(--panel-accent);
  outline-offset: 1px;
}
.wgg-more--busy {
  cursor: default;
  opacity: 0.7;
}

.wgg-list {
  flex: 1;
  min-height: 0;
  overflow: auto;
  padding: 4px 8px 12px;
}

.wgg-row {
  display: flex;
  align-items: center;
  /* 与 `ROW_HEIGHT` 严格一致：差 1px 就会让相邻两行的竖线之间出现断口，
     整条泳道看起来是虚线。 */
  min-height: 28px;
  border-radius: 6px;
  cursor: pointer;
}
.wgg-row:hover {
  background: var(--panel-hover);
}
.wgg-row:focus-visible {
  outline: 1px solid var(--panel-accent);
  outline-offset: -1px;
}
.wgg-row--expanded {
  background: var(--panel-accent-soft);
}

.wgg-graph {
  flex: 0 0 auto;
  overflow: visible;
  /* 图列右侧一条极淡的竖线 + 比行底略深一档的底色：给"这是图，那是文字"
     一个空间边界。0.5px 与行的分隔线同浓淡，不会抢线本身的注意力。 */
  background: color-mix(in srgb, var(--nm-text-primary) 5%, transparent);
  box-shadow: inset -1px 0 0 color-mix(in srgb, var(--nm-text-primary) 14%, transparent);
}
/* 线：颜色由模板内联注入（`laneColor`），这里只管形状。
 *
 * 3px（原 1.5 → 2.5 → 3）。前两档都是"读 CSS 觉得够粗"，截图像素测量才看出来
 * 实心部分只有 2 CSS px：竖线在 658px 宽的行里就是一根头发丝。3px + 下面的
 * 底色套框，才让"这是一条线"成为第一眼的事实。
 *
 * 圆头端点让"节点上方的半段"与父边曲线接得上——平头在这两个接缝处会露出
 * 半像素的缺口。 */
.wgg-line {
  stroke-width: 3;
  stroke-linecap: round;
  stroke-linejoin: round;
}
/* 第一遍的底色套框：比彩线宽 2.5px（每边 1.25px）。
   作用有两个——(a) 两条线相交时把下面那条断开，交叉点不再糊成一坨；
   (b) 把线从半透明玻璃底上"抬"起来（玻璃会把纯色线一起拖灰）。
   92% 不透明而不是 100%：留一点背景透出来，套框才像阴影而不是刷了一道白漆。 */
.wgg-casing__path {
  fill: none;
  stroke: color-mix(in srgb, var(--nm-surface-raised) 92%, transparent);
  stroke-width: 5.5;
  stroke-linecap: round;
  stroke-linejoin: round;
}
/* 穿过本行的其他分支：略降不透明度把视觉焦点留给本行节点，但不降成
   `--nm-border-subtle`——那样一粗就看不出它是彩色线了。 */
.wgg-line--through {
  opacity: 0.85;
}
/* merge 边只加粗，不改色：颜色是泳道的身份，改色会破坏"一列一色"。
   加粗 + 曲线（`linkPath` 的三次贝塞尔）已经足够区分"这条是分叉出去的"。 */
.wgg-line--merge {
  stroke-width: 3.25;
}
/* 节点：fill / stroke 由 `nodeStyle` 内联给（实心 = 普通提交，空心环 =
   合并提交）。半径 5（merge 6）：原来是 4，和 3px 的线一起看太小，
   节点读不出"这里是一个提交点"。描边用面板底色——它同时是"节点与线之间
   的一圈留白"，让节点从线里跳出来。 */
.wgg-node {
  stroke-width: 2;
}
.wgg-node--merge {
  stroke-width: 2.5;
}

.wgg-main {
  display: flex;
  align-items: center;
  gap: 6px;
  flex: 1;
  min-width: 0;
  padding: 0 8px 0 2px;
}
.wgg-hash {
  flex: 0 0 auto;
  font-family: var(--nm-font-mono);
  font-size: 11px;
  /* 颜色由模板内联给（跟随泳道）。这里只兜底一个可读色：万一变量没解析，
     也是"次要文字色"而不是继承到的正文色。 */
  color: var(--nm-text-secondary);
}

/* 引用 chip：kind 决定视觉层级（head 实底 / branch 描边 / remote 弱 / tag 警示） */
.wgg-chip {
  flex: 0 0 auto;
  max-width: 180px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  padding: 0 6px;
  border-radius: 999px;
  font-size: 10px;
  line-height: 15px;
  border: 1px solid transparent;
}
.wgg-chip--head {
  background: var(--panel-accent);
  color: var(--nm-text-on-primary);
  font-weight: 700;
}
.wgg-chip--branch {
  border-color: var(--panel-accent);
  color: var(--panel-accent);
}
.wgg-chip--remote {
  border-color: var(--nm-border-color);
  color: var(--nm-text-secondary);
}
.wgg-chip--tag {
  border-color: var(--panel-warn);
  color: var(--panel-warn);
}

.wgg-subject {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
}

.wgg-meta {
  flex: 0 0 auto;
  margin-left: auto;
  text-align: right;
  font-size: 10px;
  color: var(--nm-text-secondary);
  white-space: nowrap;
}

/* 详情条：与行同宽、缩进到内容起点，读起来是"这一行的补充"而不是另一条记录 */
.wgg-detail {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px;
  margin: 0 4px 2px;
  padding: 4px 10px;
  border-radius: 6px;
  background: var(--panel-hover);
  font-size: 11px;
  color: var(--nm-text-secondary);
}
.wgg-detail__hash {
  font-family: var(--nm-font-mono);
  color: var(--panel-accent);
  cursor: pointer;
}
.wgg-detail__hash:focus-visible {
  outline: 1px solid var(--panel-accent);
  outline-offset: 1px;
}
.wgg-detail__time {
  font-variant-numeric: tabular-nums;
}
.wgg-detail__copied {
  color: var(--panel-ok);
  font-size: 10px;
}

.wgg-error {
  display: flex;
  align-items: center;
  gap: 10px;
  margin: 8px 12px 0;
  padding: 6px 10px;
  border: 1px solid var(--panel-err);
  border-radius: 8px;
  font-size: 11px;
  color: var(--panel-err);
}
.wgg-error__text {
  flex: 1;
  min-width: 0;
  word-break: break-word;
}
.wgg-retry {
  flex: 0 0 auto;
  padding: 2px 8px;
  border-radius: 7px;
  border: 1px solid var(--panel-err);
  cursor: pointer;
}
.wgg-retry:hover {
  background: var(--panel-hover);
}
.wgg-retry:focus-visible {
  outline: 1px solid var(--panel-err);
  outline-offset: 1px;
}

.wgg-empty,
.wgg-loading {
  margin: 12px;
  font-size: 11px;
  color: var(--nm-text-secondary);
}
.wgg-loading--append {
  margin: 6px 12px;
}
</style>
