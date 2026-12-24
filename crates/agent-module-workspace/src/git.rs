//! 只读 git 采集（带硬超时）。
//!
//! 从 Core 内置模块原样搬出：行为、超时、明细配额、porcelain 解析都未改。
//! 唯一的变化是类型来自 [`crate::wire`]。

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::wire::{WorkspaceChangedEntry, WorkspaceGitCommit, WorkspaceGitGraph, WorkspaceGitInfo};

/// 单次**本地** `git` 调用的硬超时（`rev-parse` / `status` / `log` 这类）。
pub const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// 单次 `git fetch` 的硬超时。
///
/// 45s 而不是 [`GIT_TIMEOUT`]：fetch 真的会连远端，弱网或大仓库（首次拉几万
/// 个对象）下 5s 必然误判。仍然要有上限——没有上限时一个挂住的对端会把
/// 面板的「获取远端」永远转下去，而用户看不到任何进度。
pub const GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(45);
/// 每类变更明细的条数上限（已暂存 / 已修改 / 未跟踪**各算**）。
pub const CHANGED_FILES_CAP: usize = 30;

/// 单次 `git push` 的硬超时。
///
/// 60s：推送要上传对象到远端，弱网下通常比 fetch 更慢（fetch 已有 45s，
/// 这里多留一点上传余量）；仍然要有上限——没有上限时一个挂住的对端会把
/// 面板的「推送」永远转下去。
pub const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(60);

/// 单次 `git log`（提交图）的硬超时。
///
/// 10s 而不是 [`GIT_TIMEOUT`] 的 5s：`--all` 要遍历**所有**分支的提交，
/// 合并历史复杂的仓库（几百个分支 / 几万提交）在冷缓存下明显比 `status` 慢。
/// 仍然要有上限——面板的「提交图」转圈必须有尽头。
pub const GIT_GRAPH_TIMEOUT: Duration = Duration::from_secs(10);

/// 提交图单次最多回传的提交数（面板 `limit` 的上限）。
///
/// 400 是"能看清一条历史"与"一次 IPC 别塞太多"的折中：每条约 200 字节
/// （hash + 父 + 作者 + 时间 + 装饰 + 标题），400 条约 80 KB——面板侧布局
/// 是 O(行数 × 泳道数)，再多会开始掉帧，而更老的历史本来就该靠翻页。
pub const GRAPH_COMMITS_CAP: usize = 400;

/// 提交图默认回传条数（面板通常一次一屏：24px 行高 × 800px ≈ 33 行，留余量）。
pub const GRAPH_COMMITS_DEFAULT: usize = 120;

/// Outcome of one bounded `git` invocation.
enum GitOutcome {
    Ok(String),
    /// Command ran, exited non-zero (message = stderr).
    Failed(String),
    /// Spawn / timeout / pipe error (user-facing).
    Unavailable(String),
}

/// Run `git -C <dir> <args…>` with the default [`GIT_TIMEOUT`].
fn run_git(dir: &str, args: &[&str]) -> GitOutcome {
    run_git_with_timeout(dir, args, GIT_TIMEOUT)
}

/// Run `git -C <dir> <args…>` with a hard timeout. Stdout/stderr are drained
/// on dedicated threads so a verbose command cannot deadlock on a full pipe.
///
/// 超时可传入而不是写死：本地采集（`rev-parse` / `status`）几十毫秒，5s 足够
/// 且卡住要立刻放弃；而 `git fetch` 真的会连远端——同一个 5s 会把弱网下的
/// 正常 fetch 误判成超时。两者共用一个实现（同样的排空与 kill 语义），只差
/// 时间窗。
fn run_git_with_timeout(dir: &str, args: &[&str], timeout: Duration) -> GitOutcome {
    let mut child = match Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return GitOutcome::Unavailable(format!("无法执行 git: {error}")),
    };
    let mut stdout = match child.stdout.take() {
        Some(pipe) => pipe,
        None => return GitOutcome::Unavailable("无法读取 git 输出".into()),
    };
    let mut stderr = match child.stderr.take() {
        Some(pipe) => pipe,
        None => return GitOutcome::Unavailable("无法读取 git 输出".into()),
    };
    let out_reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return GitOutcome::Unavailable(format!(
                        "git 命令超时（>{}s）",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return GitOutcome::Unavailable(format!("等待 git 失败: {error}")),
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    match status {
        Some(status) if status.success() => GitOutcome::Ok(stdout),
        Some(_) => GitOutcome::Failed(stderr.trim().to_string()),
        None => GitOutcome::Unavailable("git 未返回状态".into()),
    }
}

/// `FETCH_HEAD` 的修改时间（unix 秒）。文件不存在 / 读不到 → `None`。
///
/// 只读元数据，不看内容（内容里可能有远端 URL 与凭据形态的东西）。
fn fetch_head_mtime_secs(path: &std::path::Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// 对一个目录执行 `git fetch`（**写**操作：连远端、更新 `.git/FETCH_HEAD`）。
///
/// 返回人读结果：成功为空串，失败为原因。
///
/// ## 为什么用 `fetch --all --prune` 之外的保守组合
///
/// 固定 `--all` + `--prune` 会**删除**远端已删的追踪分支——那是用户的仓库
/// 拓扑，不该由面板的一个刷新按钮替他们决定。这里只 fetch **当前分支的上游**
/// （`@{upstream}` 存在时）或默认远端（`git fetch` 不带参数），并把 `--prune`
/// 留给用户自己在终端决定。
///
/// `--quiet`：fetch 的进度输出走 stderr，几十行 "Receiving objects" 会被
/// [`run_git_with_timeout`] 原样塞进失败原因里（它对非零退出码取 stderr），
/// 而成功时我们又不看它。静默更干净。
pub fn fetch_dir(directory: &str) -> String {
    match run_git_with_timeout(directory, &["fetch", "--quiet"], GIT_FETCH_TIMEOUT) {
        GitOutcome::Ok(_) => String::new(),
        // 没有配远端（纯本地仓库）是**常态**而不是错误：说清楚，别让用户
        // 以为 fetch 坏了。
        GitOutcome::Failed(stderr) => summarize_fetch_failure(&stderr),
        GitOutcome::Unavailable(message) => message,
    }
}

/// 把 `git fetch` 的 stderr 收敛成一句人读原因。
///
/// 原始 stderr 在两处会很长：SSH 的横幅 + 重试链、镜像站的重定向说明。
/// 面板的悬停提示只放得下一两句，所以取第一条非空行；真正的细节仍在
/// `git fetch` 的终端里可复现（这是"面板给人指向"而不是"面板替代终端"）。
fn summarize_fetch_failure(stderr: &str) -> String {
    let first = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("git fetch 失败（git 未给出原因）");
    if first.contains("no remote") || first.contains("does not appear to be a git repository") {
        format!("没有可获取的远端：{first}")
    } else {
        first.to_string()
    }
}

/// 对目录执行 `git push`（推当前分支到其上游；`--quiet` 压掉进度输出）。
///
/// 返回空串 = 成功；非空 = 一句人读的失败原因（调用方据此写进该目录的
/// `error`，与 [`fetch_dir`] 同一约定）。不传 `--force` / `--force-with-lease`
/// ——推送是用户显式动作，"远端不是我能覆盖的"必须由 git 拒绝，而不是我们
/// 替他决定。
pub fn push_dir(directory: &str) -> String {
    match run_git_with_timeout(directory, &["push", "--quiet"], GIT_PUSH_TIMEOUT) {
        GitOutcome::Ok(_) => String::new(),
        GitOutcome::Failed(stderr) => summarize_push_failure(&stderr),
        GitOutcome::Unavailable(message) => message,
    }
}

/// 把 `git push` 的 stderr 收敛成一句人读原因。
///
/// push 的失败输出通常先给 `To <remote>` 之类的定位行，再给 `! [rejected]`
/// 或 `fatal:` 的真正原因——只取第一条非空行会拿到没有信息量的那行。这里
/// 优先挑带原因的行，再退回第一条非空行。
fn summarize_push_failure(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let line = lines
        .iter()
        .find(|line| {
            line.starts_with("fatal:")
                || line.starts_with("error:")
                || line.contains("[rejected]")
                || line.contains("! [remote rejected]")
        })
        .copied()
        .or_else(|| lines.first().copied())
        .unwrap_or("git push 失败（git 未给出原因）");
    if line.contains("has no upstream branch") || line.contains("No configured push destination") {
        "当前分支没有上游分支（先在终端 git push -u origin <分支> 设置上游）".to_string()
    } else if line.contains("non-fast-forward")
        || line.contains("fetch first")
        || line.contains("[rejected]")
    {
        "远端有新提交，先获取（fetch）并合并后再推送".to_string()
    } else {
        line.to_string()
    }
}
/// Collect the read-only git status of one directory (blocking; wrap in
/// `spawn_blocking` on async paths).
pub fn collect_dir_git(directory: &str) -> WorkspaceGitInfo {
    let mut info = WorkspaceGitInfo {
        directory: directory.to_string(),
        ..Default::default()
    };
    if !std::path::Path::new(directory).is_dir() {
        info.error = Some("目录不存在".into());
        return info;
    }
    match run_git(directory, &["rev-parse", "--is-inside-work-tree"]) {
        GitOutcome::Ok(out) if out.trim() == "true" => info.is_repo = true,
        GitOutcome::Ok(_) => {
            info.error = Some("不是 git 仓库".into());
            return info;
        }
        GitOutcome::Failed(stderr) => {
            // 探测失败 = 不是仓库（git 对非仓库目录退出非零）；stderr 仅留调试日志。
            tracing::debug!(directory = %directory, %stderr, "git repo probe failed");
            info.error = Some("不是 git 仓库".into());
            return info;
        }
        GitOutcome::Unavailable(message) => {
            info.error = Some(message);
            return info;
        }
    }

    // 分支名（detached HEAD 时 git 返回 "HEAD"）。
    if let GitOutcome::Ok(out) = run_git(directory, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        let branch = out.trim();
        if !branch.is_empty() {
            info.branch = Some(branch.to_string());
        }
    }
    // 上游全名（`origin/main`）。无上游时 git 退出非零 → 保持 None：
    // 面板据此不显示箭头，而不是显示一对恒为 0 的无意义数字。
    if let GitOutcome::Ok(out) = run_git(
        directory,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    ) {
        let name = out.trim();
        if !name.is_empty() && name != "@{upstream}" {
            info.upstream = Some(name.to_string());
        }
    }
    // `ahead`/`behind` 的基准时刻 = `.git/FETCH_HEAD` 的 mtime。
    //
    // 用文件时间而不是"上次我们跑 fetch 的时间"：面板重启、命令行手工 fetch、
    // 别的工具 fetch 都会更新这个文件，而模块自己记的时间只知道自己做过什么。
    // `--git-dir` 而不是拼 `<dir>/.git`：worktree / submodule 的 git 目录不在
    // 工作树里（`.git` 是一行文本指针）。
    if info.upstream.is_some() {
        if let GitOutcome::Ok(out) = run_git(directory, &["rev-parse", "--git-dir"]) {
            let git_dir = out.trim();
            if !git_dir.is_empty() {
                let path = if std::path::Path::new(git_dir).is_absolute() {
                    std::path::PathBuf::from(git_dir)
                } else {
                    std::path::Path::new(directory).join(git_dir)
                };
                info.fetched_at = fetch_head_mtime_secs(&path.join("FETCH_HEAD"));
            }
        }
    }
    // 相对上游的领先/落后（无上游时此命令失败，保持 0/0）。
    if let GitOutcome::Ok(out) = run_git(
        directory,
        &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"],
    ) {
        let mut parts = out.split_whitespace();
        info.behind = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        info.ahead = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    }
    // 变更清单（porcelain v1：XY<空格>路径；`??` = 未跟踪）。
    //
    // `core.quotepath=false`：git 默认会把非 ASCII 路径转义成八进制
    // （`"\344\270\255\346\226\207.txt"`），面板上就会显示一段谁也读不懂的
    // 转义串——文件名恰恰是这张卡片最要紧的信息。关掉转义后中文路径原样回传。
    // 含空格 / 引号 / 换行的路径仍按 porcelain v1 加引号（那是另一个问题，
    // 要彻底解决得换 `-z`，线格式会变，此处不动）。
    //
    // 明细按**类别各自**截断：一个目录里上百个未跟踪构建产物不能把仅有的几条
    // 暂存改动挤出清单——UI 上就是标题写着「已暂存 2」、点开却空空如也。
    if let GitOutcome::Ok(out) = run_git(
        directory,
        &["-c", "core.quotepath=false", "status", "--porcelain"],
    ) {
        let mut listed = [0usize; 3]; // 已暂存 / 已修改 / 未跟踪
        for line in out.lines() {
            if line.len() < 3 {
                continue;
            }
            let mut chars = line.chars();
            let x = chars.next().unwrap_or(' ');
            let y = chars.next().unwrap_or(' ');
            let path = line[3..].to_string();
            let untracked = x == '?' && y == '?';
            let staged = !untracked && x != ' ' && x != '?';
            let modified = !untracked && y != ' ' && y != '?';
            if untracked {
                info.untracked += 1;
            } else {
                if staged {
                    info.staged += 1;
                }
                if modified {
                    info.modified += 1;
                }
            }
            // 一个文件可以同时落在两类（`MM`）：任一类还有配额就收进明细，
            // 归组交给展示侧（按两列字符自行决定）。
            let room = (staged && listed[0] < CHANGED_FILES_CAP)
                || (modified && listed[1] < CHANGED_FILES_CAP)
                || (untracked && listed[2] < CHANGED_FILES_CAP);
            if room {
                if staged {
                    listed[0] += 1;
                }
                if modified {
                    listed[1] += 1;
                }
                if untracked {
                    listed[2] += 1;
                }
                info.changed_entries.push(WorkspaceChangedEntry {
                    path,
                    index: x.to_string(),
                    worktree: y.to_string(),
                });
            }
        }
        // 扁平路径表由明细派生（老前端的兼容视图），不另维护一份配额。
        info.changed_files = info
            .changed_entries
            .iter()
            .map(|e| e.path.clone())
            .collect();
    }
    // 最近一次提交：摘要与提交时间一次取出（同一子进程，不为此多跑一条）。
    //
    // 用 `%x00` 作分隔符而不是空格：subject 里可能有任意空格，摘要在最前、
    // 时间在中、subject 在尾，三段才切得干净。`%cI` = 提交者时间（ISO 8601 /
    // RFC 3339，带时区），git 2.2 起可用；更老的 git 会让整条命令失败，此时
    // 两项都留空（不显示，而不是显示错的）。
    if let GitOutcome::Ok(out) =
        run_git(directory, &["log", "-1", "--pretty=format:%h%x00%cI%x00%s"])
    {
        let mut parts = out.trim().split('\0');
        let hash = parts.next().unwrap_or("").trim();
        let time = parts.next().unwrap_or("").trim();
        let subject = parts.next().unwrap_or("").trim();
        if !hash.is_empty() {
            info.last_commit = Some(if subject.is_empty() {
                hash.to_string()
            } else {
                format!("{hash} {subject}")
            });
        }
        if !time.is_empty() {
            info.last_commit_time = Some(time.to_string());
        }
    }
    // stash 条数（只数行数，不看内容）。无 stash 时 `stash list` 输出为空、
    // 退出码 0；不在仓库里早在上面的探测就返回了，走不到这里。
    if let GitOutcome::Ok(out) = run_git(directory, &["stash", "list"]) {
        info.stash = out.lines().filter(|line| !line.trim().is_empty()).count() as u32;
    }
    info
}

// ── 提交图（2026-11：面板的「Git 图」视图） ──────────────────────────────

/// 一次 `git log` 记录内字段分隔符（不可打印，正文里不会出现）。
const FIELD_SEP: char = '\x1f';
/// 一次 `git log` 记录之间分隔符（同上：`%s` 里不可能有 RS）。
const RECORD_SEP: char = '\x1e';

/// 采集一个目录的提交图（`workspace.graph` 用）。
///
/// ## 为什么用 `--pretty` 自己定格式，而不是解析 `git log --graph`
///
/// `--graph` 的 ASCII 输出是给**等宽终端**看的：泳道用 `|` `/` `\` 拼出来，
/// 解析它等于把 git 的排版算法反推一遍（还得处理省略号、窄终端折行）。这里
/// 只取事实（hash / 父 / 作者 / 时间 / 装饰 / 标题），泳道由面板自己算——
/// 面板要的是可变行高、可点、可主题化的行，ASCII 图一个都给不了。
///
/// ## `--all` + `--date-order`
///
/// `--all` 才看得见别的分支（否则「图」只有当前分支一条直线，用户想看的分叉
/// 全在别处）；`--date-order` 让同一时间片内的提交按拓扑关系排，父提交不会
/// 出现在子提交之前——这正是泳道算法要求的顺序（面板按返回顺序逐行画）。
///
/// ## 上限与 `truncated`
///
/// 多取一条（`limit + 1`）来判断"还有没有更老的"：只看"取回了 limit 条"是
/// 不够的，提交数恰好等于 limit 时那是个假阳性。多取的那条只为判断，回传前
/// 丢掉。
pub fn collect_dir_graph(directory: &str, limit: usize, skip: usize) -> WorkspaceGitGraph {
    let limit = limit.clamp(1, GRAPH_COMMITS_CAP);
    let mut graph = WorkspaceGitGraph {
        directory: directory.to_string(),
        ..Default::default()
    };
    if !std::path::Path::new(directory).is_dir() {
        graph.error = Some("目录不存在".into());
        return graph;
    }
    match run_git(directory, &["rev-parse", "--is-inside-work-tree"]) {
        GitOutcome::Ok(out) if out.trim() == "true" => graph.is_repo = true,
        GitOutcome::Ok(_) => {
            graph.error = Some("不是 git 仓库".into());
            return graph;
        }
        GitOutcome::Failed(stderr) => {
            tracing::debug!(directory = %directory, %stderr, "git repo probe failed");
            graph.error = Some("不是 git 仓库".into());
            return graph;
        }
        GitOutcome::Unavailable(message) => {
            graph.error = Some(message);
            return graph;
        }
    }

    // HEAD 与分支：空仓库（尚无提交）里两条都会失败——那是**正常状态**，
    // 不是错误：面板显示「还没有提交」，而不是红字。
    if let GitOutcome::Ok(out) = run_git(directory, &["rev-parse", "--verify", "HEAD"]) {
        let head = out.trim();
        if !head.is_empty() {
            graph.head = Some(head.to_string());
        }
    }
    if let GitOutcome::Ok(out) = run_git(directory, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        let branch = out.trim();
        if !branch.is_empty() {
            graph.branch = Some(branch.to_string());
        }
    }

    // `-c core.quotepath=false` 与 status 那条同源：作者名 / 标题里的中文不必
    // 转义（`log` 的 `%an`/`%s` 本来不做路径转义，但装饰里的分支名可能带
    // 非 ASCII，统一关掉更省心）。
    let max_count = format!("--max-count={}", limit + 1);
    let skip_arg = format!("--skip={skip}");
    let format_arg = format!(
        "--pretty=format:%H{FIELD_SEP}%P{FIELD_SEP}%an{FIELD_SEP}%aI{FIELD_SEP}%D{FIELD_SEP}%s{RECORD_SEP}"
    );
    let args = [
        "-c",
        "core.quotepath=false",
        "log",
        "--all",
        "--date-order",
        &max_count,
        &skip_arg,
        &format_arg,
    ];
    match run_git_with_timeout(directory, &args, GIT_GRAPH_TIMEOUT) {
        GitOutcome::Ok(out) => {
            let mut commits: Vec<WorkspaceGitCommit> = Vec::new();
            for record in out.split(RECORD_SEP) {
                // 记录之间 git 会插一个换行（`\x1e` 之后、下一条之前）。
                let record = record.trim_matches(|c| c == '\n' || c == '\r');
                if record.is_empty() {
                    continue;
                }
                let mut fields = record.split(FIELD_SEP);
                let hash = fields.next().unwrap_or("").trim();
                if hash.is_empty() {
                    continue;
                }
                commits.push(WorkspaceGitCommit {
                    hash: hash.to_string(),
                    parents: fields
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .map(str::to_string)
                        .collect(),
                    author: fields.next().unwrap_or("").to_string(),
                    time: fields
                        .next()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                    refs: fields
                        .next()
                        .unwrap_or("")
                        .split(',')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect(),
                    subject: fields.next().unwrap_or("").to_string(),
                });
            }
            // 多取的那一条只用来判断截断，不进结果。
            if commits.len() > limit {
                commits.truncate(limit);
                graph.truncated = true;
            }
            graph.commits = commits;
        }
        // 空仓库 / 未出生分支：`log` 退出非零（"does not have any commits yet"）。
        // 有 HEAD 时才可能真是空历史，此时给空列表；否则当成读失败报出来。
        GitOutcome::Failed(stderr) => {
            if graph.head.is_none() {
                tracing::debug!(directory = %directory, %stderr, "git log on empty repo");
            } else {
                graph.error = Some(format!("读取提交历史失败：{}", first_line(&stderr)));
            }
        }
        GitOutcome::Unavailable(message) => graph.error = Some(message),
    }
    graph
}

/// 取一段 stderr 的首个非空行（错误提示只该占一行）。
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时 git 仓库脚手架：只 `init` + `add`，不依赖全局 git 身份。
    fn scratch_repo(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("echo-git-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let status = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&root)
            .status()
            .expect("git init");
        assert!(status.success(), "git init failed");
        root
    }

    #[test]
    fn collects_changed_entries_with_porcelain_status() {
        let root = scratch_repo("entries");
        std::fs::write(root.join("staged.txt"), "a").unwrap();
        std::fs::write(root.join("both.txt"), "b").unwrap();
        std::fs::write(root.join("loose.txt"), "c").unwrap();
        for file in ["staged.txt", "both.txt"] {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .arg("add")
                .arg(file)
                .status()
                .unwrap()
                .success());
        }
        // 暂存后再改：`AM`（同时属于已暂存与已修改两类）。
        std::fs::write(root.join("both.txt"), "b-changed").unwrap();

        let info = collect_dir_git(root.to_str().unwrap());
        assert!(info.is_repo, "{info:?}");
        assert_eq!(
            (info.staged, info.modified, info.untracked),
            (2, 1, 1),
            "{info:?}"
        );
        let find = |name: &str| {
            info.changed_entries
                .iter()
                .find(|e| e.path == name)
                .unwrap_or_else(|| panic!("{name} missing: {info:?}"))
        };
        assert_eq!(find("both.txt").index, "A");
        assert_eq!(find("both.txt").worktree, "M");
        assert_eq!(find("loose.txt").worktree, "?");
        assert_eq!(info.changed_files.len(), info.changed_entries.len());
        std::fs::remove_dir_all(&root).ok();
    }

    /// 明细配额**按类别各算**：未跟踪刷屏不能把已暂存改动挤出清单。
    #[test]
    fn changed_entries_are_capped_per_category() {
        let root = scratch_repo("cap");
        std::fs::write(root.join("a-staged.txt"), "x").unwrap();
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .arg("add")
            .arg("a-staged.txt")
            .status()
            .unwrap()
            .success());
        for i in 0..(CHANGED_FILES_CAP + 5) {
            std::fs::write(root.join(format!("z-untracked-{i:02}.txt")), "x").unwrap();
        }
        let info = collect_dir_git(root.to_str().unwrap());
        assert_eq!(info.untracked, (CHANGED_FILES_CAP + 5) as u32);
        assert_eq!(
            info.changed_entries
                .iter()
                .filter(|e| e.worktree == "?")
                .count(),
            CHANGED_FILES_CAP
        );
        assert!(
            info.changed_entries
                .iter()
                .any(|e| e.path == "a-staged.txt"),
            "staged change must survive an untracked flood: {info:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 在临时仓库里跑一条 git 命令（失败即 panic，省得测试静默通过）。
    fn git_in(root: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .unwrap_or_else(|e| panic!("git {args:?} failed to spawn: {e}"));
        assert!(status.success(), "git {args:?} failed");
    }

    /// porcelain 路径不做八进制转义：中文文件名必须原样回传，否则卡片上
    /// 显示的是 `"\344\270\255\346\226\207.txt"`，用户读不出改了哪个文件。
    #[test]
    fn porcelain_paths_are_not_escaped() {
        let root = scratch_repo("quotepath");
        std::fs::write(root.join("中文.txt"), "x").unwrap();
        let info = collect_dir_git(root.to_str().unwrap());
        assert_eq!(info.untracked, 1, "{info:?}");
        assert_eq!(info.changed_entries[0].path, "中文.txt", "{info:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 冲突（unmerged）条目原样保留两列字符，交由展示侧归类。
    ///
    /// 采集侧不解释 `UU` 的含义——归类（冲突 / 已暂存 / 已修改）是 UI 的决定。
    /// 这条测试钉住"两个 `U` 一路原样送到线格式上"。
    #[test]
    fn unmerged_entries_keep_both_status_columns() {
        let root = scratch_repo("conflict");
        git_in(&root, &["config", "user.email", "t@example.com"]);
        git_in(&root, &["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "base\n").unwrap();
        git_in(&root, &["add", "a.txt"]);
        git_in(&root, &["commit", "-q", "-m", "base"]);
        git_in(&root, &["checkout", "-q", "-b", "side"]);
        std::fs::write(root.join("a.txt"), "side\n").unwrap();
        git_in(&root, &["commit", "-q", "-am", "side"]);
        git_in(&root, &["checkout", "-q", "-"]);
        std::fs::write(root.join("a.txt"), "main\n").unwrap();
        git_in(&root, &["commit", "-q", "-am", "main"]);
        // 合并必然冲突（退出码非零，故不用 git_in）。
        let _ = std::process::Command::new("git")
            .args(["-C", root.to_str().unwrap(), "merge", "side"])
            .output();

        let info = collect_dir_git(root.to_str().unwrap());
        let entry = info
            .changed_entries
            .iter()
            .find(|e| e.path == "a.txt")
            .unwrap_or_else(|| panic!("conflict entry missing: {info:?}"));
        assert_eq!((entry.index.as_str(), entry.worktree.as_str()), ("U", "U"));
        std::fs::remove_dir_all(&root).ok();
    }

    /// 提交时间与 stash 数（2026-10）：一次 `log` 取摘要 + 时间，`stash list`
    /// 只数条数。
    #[test]
    fn collects_commit_time_and_stash_count() {
        let root = scratch_repo("time");
        git_in(&root, &["config", "user.email", "t@example.com"]);
        git_in(&root, &["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_in(&root, &["add", "a.txt"]);
        git_in(&root, &["commit", "-q", "-m", "first commit"]);

        let info = collect_dir_git(root.to_str().unwrap());
        assert_eq!(
            info.last_commit
                .as_deref()
                .map(|s| s.contains("first commit")),
            Some(true),
            "{info:?}"
        );
        // 摘要仍是 `<short-hash> <subject>`（老前端照常显示整串）
        let summary = info.last_commit.clone().unwrap();
        assert!(
            summary
                .split(' ')
                .next()
                .map(|h| h.len() >= 7)
                .unwrap_or(false),
            "{summary}"
        );
        // 时间必须是 RFC 3339（`2026-10-19T10:23:45+08:00` 这种形状）
        let time = info.last_commit_time.clone().expect("commit time");
        assert!(
            time.len() >= 19 && time.contains('T'),
            "not RFC3339: {time}"
        );
        assert_eq!(info.stash, 0, "没有 stash 时报 0");

        // 造两条 stash（stash 需要改动才能存）
        for i in 0..2 {
            std::fs::write(root.join("a.txt"), format!("stashed-{i}\n")).unwrap();
            git_in(&root, &["stash", "push", "-q", "-m", &format!("s{i}")]);
        }
        let info = collect_dir_git(root.to_str().unwrap());
        assert_eq!(info.stash, 2, "{info:?}");
        // stash 不影响工作区干净的判断
        assert_eq!(
            (info.staged, info.modified, info.untracked),
            (0, 0, 0),
            "{info:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 无提交的空仓库：两个新字段都是缺省（None / 0），不是报错。
    #[test]
    fn empty_repo_reports_no_commit_time() {
        let root = scratch_repo("empty");
        let info = collect_dir_git(root.to_str().unwrap());
        assert!(info.is_repo, "{info:?}");
        assert_eq!(info.last_commit, None);
        assert_eq!(info.last_commit_time, None);
        assert_eq!(info.stash, 0);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn non_repo_and_missing_dirs_report_cleanly() {
        let missing = collect_dir_git("/nonexistent/echo-workspace-git-test");
        assert!(!missing.is_repo);
        assert!(missing.error.unwrap_or_default().contains("目录不存在"));

        let tmp = std::env::temp_dir().join("echo-workspace-nonrepo");
        std::fs::create_dir_all(&tmp).ok();
        let non_repo = collect_dir_git(tmp.to_str().unwrap());
        assert!(!non_repo.is_repo);
        let error = non_repo.error.unwrap_or_default();
        assert!(
            error.contains("不是 git 仓库") || error.contains("无法执行 git"),
            "unexpected: {error}"
        );
    }

    // ── 提交图（`collect_dir_graph`） ────────────────────────────────────

    /// 在临时仓库里提交一次（带身份，避免依赖全局 git 配置），返回完整 hash。
    fn commit_in(root: &std::path::Path, message: &str) -> String {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=测试",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ])
            .status()
            .expect("git commit");
        assert!(status.success(), "git commit failed");
        head_of(root)
    }

    /// 取当前 HEAD 的完整 hash（测试断言用）。
    fn head_of(root: &std::path::Path) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// 用 `commit-tree` 手工搭一个合并提交（不碰工作树，DAG 形状可精确控制）。
    fn commit_tree(root: &std::path::Path, parents: &[&str], message: &str) -> String {
        // 空树 hash 是常量：不需要 index，也不引入任何文件。
        let mut args = vec![
            "-C".to_string(),
            root.to_string_lossy().to_string(),
            "-c".to_string(),
            "user.name=测试".to_string(),
            "-c".to_string(),
            "user.email=t@example.com".to_string(),
            "commit-tree".to_string(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
        ];
        for parent in parents {
            args.push("-p".to_string());
            args.push((*parent).to_string());
        }
        args.push("-m".to_string());
        args.push(message.to_string());
        let out = std::process::Command::new("git")
            .args(&args)
            .output()
            .expect("git commit-tree");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// 线性历史：新 → 旧、父指针接得上、HEAD 与分支名都在。
    #[test]
    fn graph_reports_linear_history_newest_first() {
        let root = scratch_repo("graph-linear");
        git_in(&root, &["checkout", "-q", "-b", "main"]);
        let first = commit_in(&root, "第一条");
        let second = commit_in(&root, "第二条");
        let third = commit_in(&root, "第三条");

        let graph = collect_dir_graph(root.to_str().unwrap(), 20, 0);
        assert!(graph.is_repo, "{graph:?}");
        assert_eq!(graph.head.as_deref(), Some(third.as_str()));
        assert_eq!(graph.branch.as_deref(), Some("main"));
        assert_eq!(
            graph
                .commits
                .iter()
                .map(|c| c.hash.as_str())
                .collect::<Vec<_>>(),
            vec![third.as_str(), second.as_str(), first.as_str()],
            "提交必须新 → 旧"
        );
        assert_eq!(graph.commits[0].parents, vec![second.clone()]);
        assert_eq!(graph.commits[1].parents, vec![first.clone()]);
        assert!(graph.commits[2].parents.is_empty(), "根提交没有父");
        assert_eq!(graph.commits[0].subject, "第三条");
        assert_eq!(graph.commits[0].author, "测试");
        assert!(graph.commits[0].time.is_some(), "应当带上作者时间");
        // 装饰里应当有 HEAD 指向的当前分支。
        assert!(
            graph.commits[0].refs.iter().any(|r| r.contains("main")),
            "refs: {:?}",
            graph.commits[0].refs
        );
        assert!(!graph.truncated);
        std::fs::remove_dir_all(&root).ok();
    }

    /// `limit` 是硬上限，且**多取一条**判断截断（恰好等于上限时不能误报）。
    #[test]
    fn graph_caps_commits_and_flags_truncation() {
        let root = scratch_repo("graph-cap");
        git_in(&root, &["checkout", "-q", "-b", "main"]);
        for index in 0..5 {
            commit_in(&root, &format!("c{index}"));
        }

        let capped = collect_dir_graph(root.to_str().unwrap(), 2, 0);
        assert_eq!(capped.commits.len(), 2);
        assert!(capped.truncated, "取满上限时必须标记还有更老的");

        // 正好取完：5 条上限取 5 条 → 不能再报 truncated（假阳性会让面板
        // 一直显示「还有更多」，点了却是空的）。
        let exact = collect_dir_graph(root.to_str().unwrap(), 5, 0);
        assert_eq!(exact.commits.len(), 5);
        assert!(!exact.truncated);

        // 超过总数也一样。
        let over = collect_dir_graph(root.to_str().unwrap(), 50, 0);
        assert_eq!(over.commits.len(), 5);
        assert!(!over.truncated);
        std::fs::remove_dir_all(&root).ok();
    }

    /// `skip` 用于「再取更多」：从第 N 条开始，顺序不变。
    #[test]
    fn graph_skips_older_commits() {
        let root = scratch_repo("graph-skip");
        git_in(&root, &["checkout", "-q", "-b", "main"]);
        let mut hashes = Vec::new();
        for index in 0..4 {
            hashes.push(commit_in(&root, &format!("c{index}")));
        }
        hashes.reverse(); // 新 → 旧

        let page2 = collect_dir_graph(root.to_str().unwrap(), 2, 2);
        assert_eq!(
            page2
                .commits
                .iter()
                .map(|c| c.hash.as_str())
                .collect::<Vec<_>>(),
            vec![hashes[2].as_str(), hashes[3].as_str()]
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 分叉 + 合并：`--all` 必须带上别的分支，合并提交必须有两个父。
    #[test]
    fn graph_includes_other_branches_and_merge_parents() {
        let root = scratch_repo("graph-merge");
        git_in(&root, &["checkout", "-q", "-b", "main"]);
        let base = commit_tree(&root, &[], "base");
        let left = commit_tree(&root, &[&base], "left");
        let right = commit_tree(&root, &[&base], "right");
        let merge = commit_tree(&root, &[&left, &right], "merge");
        git_in(&root, &["update-ref", "refs/heads/main", &merge]);
        git_in(&root, &["update-ref", "refs/heads/side", &right]);
        git_in(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        let graph = collect_dir_graph(root.to_str().unwrap(), 20, 0);
        assert_eq!(graph.head.as_deref(), Some(merge.as_str()));
        let merge_row = graph
            .commits
            .iter()
            .find(|c| c.hash == merge)
            .unwrap_or_else(|| panic!("merge 提交必须在图里：{graph:?}"));
        assert_eq!(merge_row.parents, vec![left.clone(), right.clone()]);
        // 另一个分支的提交也在（`--all`），且带上了分支名装饰。
        assert!(
            graph.commits.iter().any(|c| c.hash == right),
            "side 分支的提交必须出现在图里：{graph:?}"
        );
        assert!(
            graph
                .commits
                .iter()
                .any(|c| c.refs.iter().any(|r| r.contains("side"))),
            "分支名必须出现在某个提交的装饰里"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 空仓库：没有提交是**正常状态**，不该报错（否则面板会显示红字）。
    #[test]
    fn graph_on_empty_repo_has_no_commits_and_no_error() {
        let root = scratch_repo("graph-empty");
        let graph = collect_dir_graph(root.to_str().unwrap(), 20, 0);
        assert!(graph.is_repo);
        assert!(graph.commits.is_empty());
        assert!(graph.head.is_none(), "空仓库没有 HEAD 提交");
        assert!(graph.error.is_none(), "空仓库不是错误：{graph:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 非仓库 / 目录不存在：`is_repo=false` + 明确原因（面板照原话显示）。
    #[test]
    fn graph_reports_non_repo_and_missing_dir() {
        let missing = collect_dir_graph("/nonexistent/echo-graph-test", 20, 0);
        assert!(!missing.is_repo);
        assert!(missing.error.unwrap_or_default().contains("目录不存在"));

        let tmp = std::env::temp_dir().join("echo-workspace-graph-nonrepo");
        std::fs::create_dir_all(&tmp).ok();
        let non_repo = collect_dir_graph(tmp.to_str().unwrap(), 20, 0);
        assert!(!non_repo.is_repo);
        let error = non_repo.error.unwrap_or_default();
        assert!(
            error.contains("不是 git 仓库") || error.contains("无法执行 git"),
            "unexpected: {error}"
        );
    }
    /// `git push`：把当前分支推到已配置的上游；成功后返回空串、`ahead` 归零。
    #[test]
    fn push_dir_pushes_current_branch_to_upstream() {
        let root = scratch_repo("push-ok");
        let bare = std::env::temp_dir().join(format!("echo-git-push-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&bare);
        std::fs::create_dir_all(&bare).unwrap();
        git_in(&bare, &["init", "-q", "--bare"]);
        git_in(&root, &["checkout", "-q", "-b", "main"]);
        git_in(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
        commit_in(&root, "c1");
        git_in(&root, &["push", "-q", "-u", "origin", "main"]);
        commit_in(&root, "c2");
        let second = head_of(&root);
        assert_eq!(collect_dir_git(root.to_str().unwrap()).ahead, 1);

        let outcome = push_dir(root.to_str().unwrap());
        assert!(outcome.is_empty(), "push should succeed: {outcome}");
        let remote = std::process::Command::new("git")
            .args(["-C", bare.to_str().unwrap(), "rev-parse", "refs/heads/main"])
            .output()
            .unwrap();
        assert!(remote.status.success());
        assert_eq!(String::from_utf8_lossy(&remote.stdout).trim(), second);
        assert_eq!(collect_dir_git(root.to_str().unwrap()).ahead, 0);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// 没有上游：失败原因收敛成一句人读中文（不是整段 stderr）。
    #[test]
    fn push_dir_without_upstream_is_summarized() {
        let root = scratch_repo("push-no-upstream");
        git_in(&root, &["checkout", "-q", "-b", "main"]);
        commit_in(&root, "c1");
        let outcome = push_dir(root.to_str().unwrap());
        assert!(outcome.contains("上游分支"), "unexpected: {outcome}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
