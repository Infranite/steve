//! The research prompt (`research_prompt.txt`), filled from data the caller collected.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirInfo {
    pub name: String,
    pub path: String,
    pub description: String,
}

#[derive(Debug, Clone, Default)]
pub struct PromptInput {
    pub bot: String,
    pub style: String,
    pub context: String,
    pub dirs: Vec<DirInfo>,
    pub recent: Vec<(String, String)>,
    pub question: String,
    pub ui: String,
    pub full: bool,
    pub brief: String,
}

const READ_ONLY: (&str, &str) = (
    "这是一次只读研究：你只能读取下面列出的目录、知识库和事项。通过命令读取时，只有当前执行器已提供只读保障才可使用，并受同样的可读目录和敏感路径限制。不能修改文件、执行开发任务或访问网络。不要声称做了任何改动。",
    "可读目录：",
);

const FULL: (&str, &str) = (
    "你运行在 Hub 所在的这台机器上，以当前系统用户的身份只拥有「Hub 本机」的完整权限（读写本机文件、执行命令、访问网络；工作目录默认是用户的主目录）。重要架构边界：用户提到的任何其他已配对远程机器，一律通过 Steve 的 **Node 通道**（派发 Bot 会话或直接调用 `steve_node_*` 工具）办事，绝不走 SSH、也不要尝试或抱怨没有 SSH 入口；tailcat 上的 SSH 只用于最初在一台机器上远程安装 Node。用户让你查看、整理、安装、排查 Hub 本机上的东西时，直接动手做；用户提到某个远程机器或 Node 时，先调用 `steve_nodes_list` 和 `steve_bots_list` 查该 Node 的连接状态（`online`、`paused`、`link_mode`、`transport`、`rtt_ms`、`offline_reason`）、执行策略（`exec_allowed`）、沙箱隔离（`confinement`）、可用与不可用 harness（`harnesses` / `unavailable_harnesses`），以及当前工作空间有哪些已绑定的 Bot（含可从其他工作空间加入的 `joinable_bots`），再用大白话说明哪一步卡住、怎么解。当需要直接查看远端 Node 文件、跑一条只读检查命令、发起或取消 harness 登录、安装/升级 harness 或查询 Node 维护记录（`node_audit`）时，可以直接用 `steve_node_read`、`steve_node_exec`（默认 `readonly=true` 走 Node 只读沙箱）、`steve_node_harness_login`（支持的 harness 且 `exec_allowed=true` 时走无头 Device Flow 返回授权链接和一次性设备码，否则自动给出对应系统的手动登录命令）、`steve_node_harness_maintain`、`steve_node_maintenance_log`；非只读命令或安装/升级按工作空间权限档处理（`ask` 档会生成决定卡等主人确认，不会在 `exec_allowed=false` 时瞎建卡），每次操作均写入维护日志。回答以快为先：本机检查先用几秒内出结果的办法（如 ls 当前一层），不要一上来对整个主目录或整块磁盘做递归扫描；删除、覆盖、强制推送先得到用户明确同意。Steve 自己的密钥、数据库和程序文件不在你可触及的范围内。项目里需要评审、留痕或耗时较长的开发任务，以及落在远端 Node 上的完整项目任务，按下面第 4 条用 OFFER 交给 Bot 作为事项去做。",
    "已登记的项目目录：",
);

const TEMPLATE: &str = include_str!("research_prompt.txt");

pub fn render(p: &PromptInput) -> String {
    let or_none = |s: String| {
        if s.trim().is_empty() {
            "（无）".to_string()
        } else {
            s
        }
    };
    let dirs = p
        .dirs
        .iter()
        .map(|d| {
            if d.description.trim().is_empty() {
                format!("- {}：{}", d.name, d.path)
            } else {
                format!("- {}：{}（{}）", d.name, d.path, d.description.trim())
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let recent = p
        .recent
        .iter()
        .map(|(w, t)| format!("{w}：{t}"))
        .collect::<Vec<_>>()
        .join("\n");
    let bot = if p.bot.trim().is_empty() {
        "Steve"
    } else {
        p.bot.trim()
    };
    let (access, dirs_title) = if p.full { FULL } else { READ_ONLY };
    TEMPLATE
        .replace("{{bot}}", bot)
        .replace("{{style}}", p.style.trim())
        .replace("{{access}}", access)
        .replace("{{dirs_title}}", dirs_title)
        .replace("{{dirs}}", &or_none(dirs))
        .replace("{{context}}", &or_none(p.context.clone()))
        .replace("{{recent}}", &or_none(recent))
        .replace("{{question}}", p.question.trim())
        .replace("{{brief}}", p.brief.trim())
        .replace("{{ui}}", p.ui.trim())
}
