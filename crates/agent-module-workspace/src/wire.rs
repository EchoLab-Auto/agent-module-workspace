//! 线类型（与宿主 `echo-protocol` 的字段名逐字一致）。
//!
//! 为什么独立仓库里要**复制**这些类型，而不是依赖 Core 仓的 `echo-protocol`：
//!
//! - 模块仓被 Core 以 git 依赖引入（`Cargo.toml`），若模块再反过来依赖 Core
//!   仓的 crate，就成了**包级循环依赖**，Cargo 直接拒绝。
//! - 这些类型在模块里的用途只有两个：反序列化面板命令的载荷、序列化模块发给
//!   宿主的事件载荷。**两侧都是 JSON**，所以"同一份 Rust 类型"不是必需品，
//!   "同一份字段名"才是。
//!
//! 因此这里的每个 `struct` 都是**线格式的镜像**：字段名、`serde` 默认值、
//! `skip_serializing_if` 与 `echo-protocol/src/event.rs` 保持一致。改线格式时
//! 两边必须同批改（Core 仓有契约测试钉住字段名，本仓的 `wire_contract` 测试
//! 钉住镜像这边）。

use serde::{Deserialize, Serialize};

/// 工作区内的一条对话。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceConversationInfo {
    /// 稳定 id（slug；工作区内唯一，不含 `/`）。
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// 通道 id 是否为存量裸 ws 格式（`local:workspace:<ws>:<user>`）。
    #[serde(default)]
    pub legacy: bool,
    /// 会话级 API 覆盖；`None` = 跟随 persona 级。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_profile: Option<String>,
}

/// 工作区目录条目：本机（线格式 = 纯字符串）或带节点归属。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkspaceDirectory {
    /// 本机目录（线格式：纯字符串）。
    Local(String),
    /// 带节点归属的目录；`node: None` 等价于本机。
    Qualified {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
    },
}

impl WorkspaceDirectory {
    /// 本机目录条目。
    pub fn local(path: impl Into<String>) -> Self {
        Self::Local(path.into())
    }

    /// 目录路径（远程条目返回其绝对路径部分）。
    pub fn path(&self) -> &str {
        match self {
            Self::Local(path) => path,
            Self::Qualified { path, .. } => path,
        }
    }

    /// 归属节点（本机为 `None`）。
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Qualified { node, .. } => node.as_deref(),
        }
    }

    /// 是否声明为远程目录。
    pub fn is_remote(&self) -> bool {
        self.node().is_some()
    }
}

impl From<&str> for WorkspaceDirectory {
    fn from(value: &str) -> Self {
        Self::Local(value.to_string())
    }
}

impl From<String> for WorkspaceDirectory {
    fn from(value: String) -> Self {
        Self::Local(value)
    }
}

/// 一个工作区会话：名称 + 多个工作区目录 + 对话列表。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSessionInfo {
    /// 稳定 id（空 = 依名称生成 slug）。
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub directories: Vec<WorkspaceDirectory>,
    /// 空 = 仅存量主对话（读取期惰性补位，不落盘）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conversations: Vec<WorkspaceConversationInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_conversation: Option<String>,
}

/// 变更文件明细（路径 + porcelain 两列状态字符）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceChangedEntry {
    pub path: String,
    #[serde(default)]
    pub index: String,
    #[serde(default)]
    pub worktree: String,
}

/// 单个目录的 git 快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceGitInfo {
    pub directory: String,
    pub is_repo: bool,
    #[serde(default)]
    pub branch: Option<String>,
    /// 上游引用（`origin/main` 这类全名）；`None` = 没配上游。
    ///
    /// 面板据此区分两种「0/0」：**没有上游**（永远 0，箭头不该出现）与
    /// **与上游同步**（真的是 0）。只靠 `ahead`/`behind` 两个数字看不出来。
    #[serde(default)]
    pub upstream: Option<String>,
    /// `ahead` / `behind` 的**基准时刻**（unix 秒，= `.git/FETCH_HEAD` 的
    /// 修改时间；取不到为 `None`）。
    ///
    /// ## 为什么必须回传它
    ///
    /// 这两个数字算的是 `HEAD` 与**本地记录的远端**之差，而那条记录只有
    /// `git fetch` 才更新。不标明基准时间，一个陈旧的记录会长期伪装成
    /// 「5 个提交没推上去」——2026-11 现场：`origin` 指向的镜像挂了几天，
    /// `origin/main` 停在旧提交，卡片一直显示 ↑5，而远端其实早就收到了。
    ///
    /// 面板据此在悬停提示里写「相对于 X 分钟前的远端」，并在超过阈值时提示
    /// 点一下 fetch。
    #[serde(default)]
    pub fetched_at: Option<i64>,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    #[serde(default)]
    pub staged: u32,
    #[serde(default)]
    pub modified: u32,
    #[serde(default)]
    pub untracked: u32,
    /// 变更文件路径（扁平表，老前端兼容视图；由 `changed_entries` 派生）。
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub changed_entries: Vec<WorkspaceChangedEntry>,
    #[serde(default)]
    pub last_commit: Option<String>,
    /// 最近一次提交的**提交者时间**（RFC 3339；取不到为 None）。
    ///
    /// 与 `last_commit` 分开传：面板要算"3 分钟前"这类相对时间，塞进摘要
    /// 就只能靠解析字符串，一改摘要格式就静默失效。取不到时留 None，面板
    /// 不显示时间——比显示一个假时间诚实。
    #[serde(default)]
    pub last_commit_time: Option<String>,
    /// stash 条目数（`git stash list` 行数；只读计数，不碰内容）。
    ///
    /// stash 是"我以为处理了、其实还挂在那儿"的东西，攒到十几个才发现通常
    /// 已经忘了哪个是哪个。只数条数，不列出内容（内容可能含密钥）。
    #[serde(default)]
    pub stash: u32,
    #[serde(default)]
    pub error: Option<String>,
}

/// 提交图里的一条提交（`workspace.gitGraph` 的载荷单元，2026-11）。
///
/// ## 为什么带 `parents` 而不只给「第几个父」
///
/// 泳道布局完全由「谁是谁的父」决定：面板要自己算哪条线并到哪条、哪里分叉。
/// 让 Core 算好行列位置再传会把这套几何焊死在 Rust 侧——面板想换画法（横排 /
/// 紧凑模式）就得改协议。传拓扑，画法归面板。
///
/// ## 为什么 `refs` 是原样字符串
///
/// `git log --pretty=%D` 给的是 `HEAD -> main, origin/main, tag: v1.0` 这种
/// 混合修饰串，面板按 `HEAD ->` / `tag:` / 含 `/` 分成四类上色。这里**不**预
/// 分类：分类规则是展示决定，而且以后加一类（比如 `refs/stash`）不该动协议。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceGitCommit {
    /// 完整 hash（面板自己缩写，缩写长度是展示决定）。
    pub hash: String,
    /// 父提交 hash（合并提交有 2 个以上；根提交为空）。
    #[serde(default)]
    pub parents: Vec<String>,
    /// 作者名（`%an`）。
    #[serde(default)]
    pub author: String,
    /// 作者时间（RFC 3339，`%aI`）；取不到为 `None`——不编造时间。
    #[serde(default)]
    pub time: Option<String>,
    /// 装饰（`%D` 原样）：`HEAD -> main`、`origin/main`、`tag: v1.0` 等。
    #[serde(default)]
    pub refs: Vec<String>,
    /// 首行标题（`%s`）。
    #[serde(default)]
    pub subject: String,
}

/// 一个目录的提交图快照（`workspace.gitGraph` 的返回值，经 `ModuleInvokeResult.data`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceGitGraph {
    pub directory: String,
    pub is_repo: bool,
    /// HEAD 指向的提交；空仓库（尚无提交）为 `None`。
    #[serde(default)]
    pub head: Option<String>,
    /// 当前分支名（detached 时 git 回 `HEAD`）。
    #[serde(default)]
    pub branch: Option<String>,
    /// 提交，**新 → 旧**（`--date-order`，面板直接按序渲染）。
    #[serde(default)]
    pub commits: Vec<WorkspaceGitCommit>,
    /// 是否可能还有更老的提交（取回条数达到了上限）。
    ///
    /// 面板据此显示「再取更多」；不传的话面板只能靠"这页刚好满了"去猜，
    /// 而那在提交数正好等于上限时是错的。
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// 文件浏览器中的一个条目。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    #[serde(default)]
    pub size: u64,
}

/// 目录选择器的浏览根。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrowseRoot {
    pub label: String,
    pub path: String,
}

#[cfg(test)]
mod wire_contract {
    use super::*;

    /// 目录条目的线格式与 Core 的 `echo-protocol` 一致：本机 = 纯字符串，
    /// 带节点 = 表形式。这是面板/旧数据兼容的**唯一**依据。
    #[test]
    fn directory_wire_shape_matches_core() {
        let local = serde_json::to_value(WorkspaceDirectory::local("/srv/a")).unwrap();
        assert_eq!(local, serde_json::json!("/srv/a"));
        let qualified = WorkspaceDirectory::Qualified {
            path: "/srv/b".into(),
            node: Some("gpu".into()),
        };
        assert_eq!(
            serde_json::to_value(&qualified).unwrap(),
            serde_json::json!({"path": "/srv/b", "node": "gpu"})
        );
        // untagged：两种形态都能读回来（旧数据迁移路径）。
        let back: Vec<WorkspaceDirectory> = serde_json::from_value(
            serde_json::json!(["/srv/a", {"path": "/srv/b", "node": "gpu"}, {"path": "/srv/c"}]),
        )
        .unwrap();
        assert_eq!(back[0].path(), "/srv/a");
        assert!(back[0].node().is_none());
        assert_eq!(back[1].node(), Some("gpu"));
        assert!(!back[2].is_remote(), "node 缺省 = 本机");
    }

    /// 会话 JSON 的键名：面板命令载荷按这些名字发来。
    #[test]
    fn session_keys_are_stable() {
        let session = WorkspaceSessionInfo {
            id: "proj".into(),
            name: "Proj".into(),
            description: String::new(),
            directories: vec![WorkspaceDirectory::local("/srv/a")],
            conversations: vec![],
            last_conversation: None,
        };
        let value = serde_json::to_value(&session).unwrap();
        assert_eq!(value["id"], "proj");
        assert_eq!(value["directories"][0], "/srv/a");
        // 空的 conversations / last_conversation 不落键（与 Core 相同）。
        assert!(value.get("conversations").is_none());
        assert!(value.get("last_conversation").is_none());
    }
}
