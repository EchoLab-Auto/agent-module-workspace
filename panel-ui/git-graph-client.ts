//! `workspace.gitGraph` 的面板 helper：请求 / 回包配对 + 超时收敛。
//!
//! 面板用通用调用通道发（模块侧已实现）：
//!
//! ```jsonc
//! {"InvokeModuleOp":{"module":"echo-agent.workspace","method":"workspace.gitGraph",
//!   "payload":{"team_id":"t","session_id":"<工作区 id>","directory":"/abs",
//!              "limit":120,"skip":0,"request_id":"g-1"}}}
//! ```
//!
//! 模块回 `ModuleInvokeResult { module, method, ok, data, error }`，成功时
//! `data.request_id` 原样回显。配对规则：
//!
//! 1. **只认 `data.request_id`**：Core 把 `ModuleInvokeResult` 广播给所有
//!    Panel 窗口，"本窗口最近发了一条"不能证明回包归属；并发两个目录时更会
//!    串包。每次请求生成唯一 id，回包 id 必须命中 in-flight 表。
//! 2. 失败回包（`ok:false`）按契约没有 `data`，也就没有 id。此时若本窗口
//!    **恰好只有一条** pending，就按它收敛（读操作，最坏结果是提前报错、用户
//!    重试）；有多条 pending 时无法证明归属，一律不认领，让各自按 12s 超时
//!    收敛。写操作不能这样放宽（见 `workspace-conversation-delete.ts`）。
//! 3. 回包目录与请求目录不一致 → reject：这是协议层串包，不是展示问题。
//! 4. 每次请求都有自己的计时器：事件丢了也不会永远 await 下去。
//!
//! ## 为什么不像删除那样把 pending 写进 store
//!
//! 提交图是**只读**的、一次一屏：请求的"状态"只有 loading / 结果 / 错误，
//! 由视图组件持有即可。写进 store 反而要维护"哪个目录的结果是最新的"，
//! 而视图切换后旧结果本来就没有复用价值（刷新一次只要几十毫秒）。

import { sendCommand } from '@echo-agent/panel';
import type { GraphCommit } from './git-graph';

/** 工作区模块 id（与 Rust `MODULE_ID` 同值）。 */
export const MODULE_ID = 'echo-agent.workspace';
/** 模块私有方法名（与 Rust `commands::GIT_GRAPH` 同值）。 */
export const GIT_GRAPH_METHOD = 'workspace.gitGraph';

/**
 * 回包收敛窗口。
 *
 * 12s：提交图要跑一次 `git log`，大仓库（十万提交 + 引用装饰）可能几秒；
 * 比面板动作的 8s 长，是因为这条命令天生比 `git status` 重。代价是断连时
 * 用户最多等 12s 才看到"超时"——所以断连时 `sendCommand` 会直接返回 false，
 * 当场失败，不会走到计时器。
 */
export const GIT_GRAPH_TIMEOUT_MS = 12_000;

/** 模块回包归一后的结果。 */
export interface GitGraphResult {
  directory: string;
  isRepo: boolean;
  /** HEAD 提交（无提交 / 非仓库时为 null）。 */
  head: string | null;
  branch: string | null;
  /** 已按模块顺序（新→旧）排好，直接用于渲染。 */
  commits: GraphCommit[];
  /** true = 可能还有更老的提交（`skip` 再取）。 */
  truncated: boolean;
  /** 目录级失败（例如"不是 git 仓库"）；`ok:true` 时也可能有值。 */
  error: string | null;
}

export interface GitGraphRequest {
  teamId: string | null;
  /** **工作区 id**（不是对话会话 id；调用方负责解析）。 */
  sessionId: string;
  directory: string;
  limit?: number;
  skip?: number;
  /** 目标运行区域（多上游路由）；由视图从壳 props 透传。 */
  core?: string | null;
}

interface Pending {
  requestId: string;
  directory: string;
  /** 请求时指定的运行区域（多上游配对用；null = 单上游 / 未指定）。 */
  core: string | null;
  timer: ReturnType<typeof setTimeout>;
  resolve: (result: GitGraphResult) => void;
  reject: (error: Error) => void;
}

const pending = new Map<string, Pending>();
let counter = 0;

function nextRequestId(): string {
  counter += 1;
  return `g-${counter}`;
}

function normalizeDirectory(directory: string): string {
  return directory.replace(/\/+$/, '');
}

function asString(value: unknown): string | null {
  return typeof value === 'string' && value ? value : null;
}

/**
 * 把 `data.commits` 归一成 `GraphCommit[]`。
 *
 * 逐字段收敛而不是 `as GraphCommit[]`：模块版本较旧 / 字段被裁剪时，缺字段
 * 只应让那一行显示得朴素，不该把整张图打成白屏（`parents` 缺失会让布局算法
 * 直接 `.map` 崩掉）。坏条目（无 hash）跳过——没有 hash 就无法配对父边。
 */
function normalizeCommits(value: unknown): GraphCommit[] {
  if (!Array.isArray(value)) return [];
  const commits: GraphCommit[] = [];
  for (const item of value) {
    if (!item || typeof item !== 'object') continue;
    const raw = item as Record<string, unknown>;
    const hash = asString(raw.hash);
    if (!hash) continue;
    const parents = Array.isArray(raw.parents)
      ? raw.parents.filter((parent): parent is string => typeof parent === 'string' && !!parent)
      : [];
    const refs = Array.isArray(raw.refs)
      ? raw.refs.filter((ref): ref is string => typeof ref === 'string')
      : [];
    commits.push({
      hash,
      parents,
      author: asString(raw.author) ?? '',
      time: asString(raw.time),
      refs,
      subject: asString(raw.subject) ?? '',
    });
  }
  return commits;
}

function normalizeResult(raw: Record<string, unknown>, fallbackDirectory: string): GitGraphResult {
  return {
    directory: asString(raw.directory) ?? fallbackDirectory,
    // 缺 `is_repo` 视为仓库：老模块只会在仓库上回提交图；把它当 false 会让
    // 有提交的图被"不是 git 仓库"空态盖住。
    isRepo: raw.is_repo !== false,
    head: asString(raw.head),
    branch: asString(raw.branch),
    commits: normalizeCommits(raw.commits),
    truncated: raw.truncated === true,
    error: asString(raw.error),
  };
}

/**
 * 认领一条没有 `request_id` 的失败回包。
 *
 * 只在"本窗口恰好一条 pending"时生效。多窗口下可能错认别的窗口的失败——
 * 但这是只读请求：错认的代价是一次可见的错误 + 用户点重试，而放着不管的
 * 代价是 12s 假装在加载。两者都难受，前者更快给出真相。
 */
function failUnidentified(message: string): void {
  if (pending.size !== 1) return;
  const item = [...pending.values()][0];
  clearTimeout(item.timer);
  pending.delete(item.requestId);
  item.reject(new Error(message));
}

/**
 * 请求一张提交图。
 *
 * @returns 配对成功的回包；`ok:false` / 无法路由 / 超时都以 Error reject。
 */
export function requestGitGraph(input: GitGraphRequest): Promise<GitGraphResult> {
  const { teamId, sessionId, directory } = input;
  if (!sessionId || !directory) {
    return Promise.reject(new Error('读取提交图缺少工作区或目录'));
  }

  const requestId = nextRequestId();
  return new Promise<GitGraphResult>((resolve, reject) => {
    const timer = setTimeout(() => {
      if (!pending.delete(requestId)) return;
      reject(
        new Error(
          `读取提交图超时（${GIT_GRAPH_TIMEOUT_MS / 1000} 秒）：未收到可匹配回执（${directory}）。` +
            '可能是模块未挂载、目录无响应，或回包被其他窗口收走；可点刷新重试。',
        ),
      );
    }, GIT_GRAPH_TIMEOUT_MS);

    pending.set(requestId, { requestId, directory, core: input.core ?? null, timer, resolve, reject });

    const sent = sendCommand(
      {
        InvokeModuleOp: {
          module: MODULE_ID,
          method: GIT_GRAPH_METHOD,
          payload: {
            team_id: teamId,
            session_id: sessionId,
            directory,
            // 可选字段缺省时不写进载荷：旧模块按自己的默认值处理，比收到
            // `undefined`（JSON 里会消失，但类型上仍可能出现）更明确。
            ...(input.limit !== undefined ? { limit: input.limit } : {}),
            ...(input.skip !== undefined ? { skip: input.skip } : {}),
            request_id: requestId,
          },
        },
      },
      input.core ?? undefined,
    );

    if (!sent) {
      // 未连接 / 多上游解析不出目标：当场失败，不登记 pending（否则只会等超时）。
      clearTimeout(timer);
      pending.delete(requestId);
      reject(new Error('无法路由到 Core（未连接，或尚未确定该人格所属运行区域）'));
    }
  });
}

/**
 * 消费一条事件。
 *
 * @returns true = 这是 `workspace.gitGraph` 的回包（无论配对成功与否），调用方
 *   应拦下、不进壳的通用 reducer；false = 与本模块无关。
 */
export function consumeGitGraphResult(event: unknown): boolean {
  const body = (
    event as {
      ModuleInvokeResult?: {
        module?: unknown;
        method?: unknown;
        ok?: unknown;
        data?: unknown;
        error?: unknown;
        core?: unknown;
      };
    } | null
  )?.ModuleInvokeResult;
  if (!body || body.module !== MODULE_ID || body.method !== GIT_GRAPH_METHOD) return false;

  const raw = (body.data ?? null) as Record<string, unknown> | null;
  const requestId = raw && typeof raw.request_id === 'string' ? raw.request_id : null;

  if (!requestId) {
    if (body.ok === false) {
      const message = asString(body.error) ?? '读取提交图失败（模块未给出原因）';
      failUnidentified(message);
    }
    // 成功却没有 id 的回包无法证明归属（别的窗口 / 迟到）：丢弃，让请求按
    // 自己的超时收敛，绝不拿它去填某个恰好等着的目录。
    return true;
  }

  const item = pending.get(requestId);
  if (!item) return true; // 迟到 / 别的窗口 / 已超时：丢弃

  const envelopeCore = asString(body.core);
  // 多上游：回包若锚定了另一个 core，就不是发给本请求的。保留 pending 让它
  // 按自己的超时收敛（Core 只广播，不会补发第二份）。
  if (envelopeCore && item.core && envelopeCore !== item.core) return true;

  clearTimeout(item.timer);
  pending.delete(requestId);

  if (body.ok === false) {
    item.reject(new Error(asString(body.error) ?? '读取提交图失败（模块未给出原因）'));
    return true;
  }
  if (!raw) {
    item.reject(new Error('提交图回包缺少 data（模块版本可能较旧）'));
    return true;
  }

  const returned = asString(raw.directory);
  if (returned && normalizeDirectory(returned) !== normalizeDirectory(item.directory)) {
    item.reject(
      new Error(`提交图回包目录与请求不一致（请求 ${item.directory}，回包 ${returned}）`),
    );
    return true;
  }

  item.resolve(normalizeResult(raw, item.directory));
  return true;
}

/**
 * 清空 in-flight 表（测试 / 重连用）。
 *
 * 只清计时器、不 reject：调用方（组件卸载、测试结束）不需要为每个未完成请求
 * 写 catch；真正的超时收敛由下一次请求自己的计时器负责。
 */
export function resetGitGraphClientForTest(): void {
  for (const item of pending.values()) clearTimeout(item.timer);
  pending.clear();
  counter = 0;
}

/** 当前 in-flight 条数（测试断言"回包被忽略、请求仍在等"用）。 */
export function pendingGitGraphCount(): number {
  return pending.size;
}
