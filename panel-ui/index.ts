//! Workspace 模块的 Panel UI 扩展入口。
//! 只有显式加入 PANEL_UI_EXTENSIONS 的构建才会加载本模块。

import { watch } from 'vue';
import {
  currentTeam,
  definePanelExtension,
  registerPanelExtension,
  sendCommand,
  state,
  teamModuleEnabled,
  teamToolAvailable,
  type PanelAppContext,
  type WorkspaceSessionInfo,
} from '@echo-agent/panel';
import WorkspacePanel from './components/sessions/WorkspacePanel.vue';
import WorkspaceFilesRail from './components/files/WorkspaceFilesRail.vue';
import WorkspaceGitCard from './components/git/WorkspaceGitCard.vue';
import WorkspaceGitGraph from './components/git/WorkspaceGitGraph.vue';
import { ensureWorkspaceSessions } from './workspace-prefetch';
import { changedCount, conflictCount } from './git-changes';
import {
  LOCAL_DEFAULT_SESSION,
  decideOnWorkspaceBroadcast,
  localSessionProjection,
  noteLocalActivateIntent,
  parseWorkspaceChannelId,
  recordWorkspaceDecision,
  hasRecentLocalActivateIntent,
  takeLocalActivateIntent,
  workspacePickIntent,
} from './workspace';
import { consumeEvent, gitSessionKey, resetCaches, workspace, workspaceRevision } from './workspace-store';
import {
  consumeConversationDeleteResult,
  resetConversationDeletes,
} from './workspace-conversation-delete';
import {
  consumeSessionWriteResult,
  resetSessionWrites,
} from './workspace-writes';
import { consumeGitGraphResult } from './git-graph-client';
import { consumeGitPushResult } from './git-push-client';

function available(teamId: string | null): boolean {
  const team = teamId === null ? currentTeam(state) : state.teams.find((item) => item.id === teamId) ?? null;
  return !!team && teamModuleEnabled(team, 'echo-agent.workspace') && teamToolAvailable(team, 'workspace');
}

function workspaceCard(teamId: string | null): WorkspaceSessionInfo | null {
  const scope = teamId ?? state.teams[0]?.id ?? null;
  if (!available(scope) || workspace.teamId !== scope) return null;
  const own = parseWorkspaceChannelId(state.windowSessionId ?? '')?.workspaceId ?? null;
  const target = own ?? workspace.active;
  if (!target) return null;
  return workspace.sessions.find((session) => session.id === target) ?? null;
}

function sendWorkspaceActivate(context: PanelAppContext, id: string | null, conversation: string | null = null): void {
  noteLocalActivateIntent(id, conversation);
  sendCommand({
    ActivateWorkspaceSession: {
      team_id: context.teamId.value ?? undefined,
      id,
      conversation: id ? conversation : undefined,
    },
  });
}

/** `setup` 里赋值；hooks.resync 没有 context 参数，只能经它转一次。 */
let resyncWorkspace: () => void = () => {};

function setup(context: PanelAppContext): void {
  // 依赖**结构版本号**：`workspace` 是普通对象，直接 watch 它的属性不会触发
  //（这些字段是模块自己的，不是壳的 reactive state）。
  watch(
    () => workspaceRevision.value,
    () => {
      if (workspace.teamId !== context.teamId.value) return;
      const mine = takeLocalActivateIntent(workspace.active, workspace.activeConversation);
      const decision = decideOnWorkspaceBroadcast({
        currentSessionId: context.sessionId.value,
        active: workspace.active,
        activeConversation: workspace.activeConversation,
        sessions: workspace.sessions,
        hasLocalIntent: mine,
      });
      recordWorkspaceDecision({
        active: workspace.active,
        activeConversation: workspace.activeConversation,
        current: context.sessionId.value,
        mine,
        decision,
      });
      if (decision.kind !== 'keep' && context.sessionId.value !== decision.next) {
        context.setSession(decision.next, `workspace-${decision.kind}`);
      }
    },
  );

  let fetchKey = '';
  let connectionEpoch = 0;
  let wasConnected = false;
  watch(
    [() => state.connected, () => state.teams, () => context.teamId.value],
    () => {
      if (!state.connected) {
        fetchKey = '';
        wasConnected = false;
        // 断连 = 新基线：未完成的写请求全部作废，避免旧计时器改新状态。
        resetConversationDeletes();
        resetSessionWrites();
        return;
      }
      if (!wasConnected) {
        connectionEpoch += 1;
        wasConnected = true;
        // 重连 = 新基线：按路径 / 按会话的缓存全部作废（列表由下面的请求重建）。
        resetCaches();
      }
      const team = currentTeam(state);
      if (!team || !teamModuleEnabled(team, 'echo-agent.workspace')) return;
      const key = `${team.core ?? ''}:${team.id}`;
      if (fetchKey === `${connectionEpoch}:${key}`) return;
      fetchKey = `${connectionEpoch}:${key}`;
      sendCommand({ RequestWorkspaceSessions: { team_id: team.id } });
    },
    { immediate: true },
  );

  // 宿主通知「丢了帧 / 用户点了重新加载」时调用（Panel 的 hooks.resync）：
  // 扩展的投影（会话列表 / git 快照 / 文件树）活在扩展内存里，壳补不了，
  // 只能按"新基线"重拉一份（2026-12）。
  resyncWorkspace = () => {
    if (!state.connected) return;
    connectionEpoch += 1;
    fetchKey = '';
    wasConnected = true;
    const team = currentTeam(state);
    if (!team || !teamModuleEnabled(team, 'echo-agent.workspace')) return;
    const key = `${team.core ?? ''}:${team.id}`;
    fetchKey = `${connectionEpoch}:${key}`;
    sendCommand({ RequestWorkspaceSessions: { team_id: team.id } });
    const card = workspaceCard(team.id);
    if (card) {
      sendCommand({
        RequestWorkspaceGitStatus: { team_id: team.id, session_id: card.id },
      });
    }
  };
}

registerPanelExtension(definePanelExtension({
  id: 'echo-agent.workspace',
  hooks: {
    setup,
    resync() {
      resyncWorkspace();
    },
    teamLanding(teamId) {
      if (workspace.teamId !== teamId) return LOCAL_DEFAULT_SESSION;
      return localSessionProjection(workspace.active, workspace.activeConversation, workspace.sessions);
    },
    acceptEvent(event) {
      // 模块私有方法的回执（`ModuleInvokeResult`）按 request_id 配对；
      // 命中、迟到、别的窗口的回包都由本扩展消化，不进入壳的通用 reducer。
      // 提交图排在最前：它只读、量大（120 条提交），不该在壳的通用 reducer
      // 里被逐帧丢弃一遍。
      if (consumeGitGraphResult(event)) return false;
      // 推送的回执只按 module/method 认领（它与 fetch 共用状态快照，不配对）。
      if (consumeGitPushResult(event)) return false;
      if (consumeConversationDeleteResult(event)) return false;
      // 会话增删的带回执写通道（2026-12）：同样按 request_id 配对。
      if (consumeSessionWriteResult(event)) return false;
      // 工作区自己的三帧（会话列表 / git 状态 / 目录浏览）由本扩展归约，
      // 不进壳的通用 reducer——壳里没有工作区的字段。
      if (consumeEvent(event)) return false;
      const error = (event as { Error?: { session_id?: string | null; message?: string } }).Error;
      if (!error || error.session_id || typeof error.message !== 'string') return true;
      const activationNotice = /^(已激活工作区会话|已取消工作区会话激活)/.test(error.message);
      return !activationNotice || hasRecentLocalActivateIntent();
    },
    toolPresentation(tool) {
      // 工作区工具（`workspace`）的图标归本模块；壳不认识这个名字。
      return tool.name === 'workspace' ? { icon: 'workspace' } : null;
    },
    sessionPresentation(session) {
      return parseWorkspaceChannelId(session.id) ? { tag: '工作区', tagTone: 'accent' } : null;
    },
    canConfigureSessionApi(session) {
      return parseWorkspaceChannelId(session.id) !== null;
    },
    beforeSessionPick(id, context) {
      const intent = workspacePickIntent(
        id,
        workspace.active,
        workspace.activeConversation,
        workspace.teamId === context.teamId.value,
        workspace.sessions,
      );
      if (intent.kind === 'activate') sendWorkspaceActivate(context, intent.workspaceId, intent.conversation);
      else if (intent.kind === 'deactivate') sendWorkspaceActivate(context, null);
    },
  },
  railCardSlots: ['files', 'git'],
  entries: [{
    id: 'sessions',
    label: '工作区',
    title: '工作区会话',
    icon: 'folder',
    when: ({ teamId }) => available(teamId),
    prefetch: ({ teamId, core }) => { ensureWorkspaceSessions(teamId, core); },
  }],
  // 入口按钮（entries）与弹层（overlays）是**两个独立注册面**：只登记 entries
  // 会有按钮但点开无内容（2026-11 事故：编辑时误删这一行）。两处 `id` 必须
  // 都是 `sessions`——点击时 Panel 用 `extension:<id>:sessions` 去 overlays 里
  // 找同 id 的组件。
  // 提交图是**覆盖面板**而不是主区视图（2026-11 用户明确要求"悬浮在中间主
  // 窗口"）：看图是"扫一眼就关"的动作，而主区视图会被记成"我现在在做的事"
  // ——刷新后还停在提交图上、聊天被顶掉，那不是看历史该有的代价。
  //
  // `padded: false`：本组件自带标题栏（目录 chips）与唯一的滚动区，外壳再加
  // 18px 会让标题栏的分隔线不贴边、看着像浮在中间的一条线（与内置「上下文
  // 占用」面板同一处理）。
  //
  // 它**没有**对应的 `entries` 入口：唯一打开方式是哪张卡的哪个目录（目录
  // 是必需参数），从入口行打开会得到一个不知道该显示谁的空面板。
  overlays: [
    { id: 'sessions', label: '工作区会话', component: WorkspacePanel },
    { id: 'gitgraph', label: '提交图', component: WorkspaceGitGraph, padded: false },
  ],
  railCards(teamId) {
    // 读一次结构版本号：`workspace` 是**普通对象**（见 workspace-store.ts），
    // 不读它就等于卡片列表不依赖它——回包晚到时会一直沿用首帧算出的空列表，
    // 直到某个无关的 `state.*` 变化碰巧把 computed 顶翻（2026-11 用户看到的
    // 「文件浏览器时有时无、过一会儿又自己出现」就是这个）。
    void workspaceRevision.value;
    const session = workspaceCard(teamId);
    if (!session) return [];
    const scope = teamId ?? state.teams[0]?.id ?? null;
    // 键与卡片同源（`gitSessionKey` 含人格 + core）：写在这里的第二套拼法迟早
    // 与卡片不一致，表现为徽标有数字、点开却是一张空卡。
    const dirs =
      workspace.gitBySession[gitSessionKey(state.activeRegion, scope, session.id)] ??
      workspace.gitBySession[gitSessionKey(state.activeRegion, null, session.id)] ??
      [];
    // 徽标口径与卡内一致（`git-changes.ts::changedCount`：按文件去重，冲突只算
    // 一次）；冲突另算一句提示——它是要最早看到的那条信息，但不该把徽标数字再
    // 放大一份。
    const changed = dirs.reduce((sum, dir) => sum + changedCount(dir), 0);
    const conflicts = dirs.reduce((sum, dir) => sum + conflictCount(dir), 0);
    const countTitle = conflicts
      ? `${changed} 项变更，其中 ${conflicts} 个冲突未解决`
      : changed
        ? `${changed} 项变更`
        : undefined;
    return [
      {
        id: 'files',
        title: `文件浏览器 · ${session.name}`,
        // 这份内容自带滚动区（树 `flex: 1` + `overflow-y: auto`），需要卡体
        // 给它真实高度：默认 80px 的最小高度里，卡头就吃光，
        // 200 = 「树可见约 75px ≈ 3 行」的下限，同时保住右侧栏原有分配：
        // 1920×1080 下 818px 列高减去两张紧凑卡与间距后，剩 397px 由
        // 本卡 + Git + Shell 三张平分——取 200 后另两张各得 ~88（仍在它们
        // 的 80px 下限之上，不会把列顶到整列滚动）。
        minHeight: 200,
        component: WorkspaceFilesRail,
        componentProps: { session, teamId: scope },
      },
      {
        id: 'git',
        title: 'Git 状态',
        count: changed,
        countTitle,
        component: WorkspaceGitCard,
        componentProps: { session, teamId: scope },
      },
    ];
  },
}));
