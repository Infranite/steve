//! The code-side guards on the router: the model proposes, these rules have the last
//! word, so a wrong model never quietly turns a question into an item. Pure functions, table-tested.

use crate::gateway::{Offer, Route};
use regex::Regex;
use std::sync::LazyLock;

/// What the message was decided to be, and which rule (if any) changed the model's kind.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub kind: String,
    /// the rule that changed the kind: "1".."6"; `None` when the model's kind stands
    pub guard: Option<&'static str>,
    /// work to offer after research or an answer (inline answer + clickable offer cards)
    pub offers: Vec<Offer>,
}

/// A guest conversation (an IM space): what the turn may become there. Configuration,
/// talking to items, corrections and the router's own clarifying questions never come from a chat
/// (→ an answer); research and items only
/// when the host allows them — otherwise work is answered in place and offered to you instead
/// (`guard = "guest"` when this changed the kind).
pub fn for_guest(d: Decision, r: &Route, research: bool, items: bool) -> Decision {
    let fallback_offer = || {
        if !d.offers.is_empty() {
            d.offers.clone()
        } else if !r.title.trim().is_empty() {
            vec![Offer::new(
                r.title.clone(),
                if r.goal.trim().is_empty() {
                    r.title.clone()
                } else {
                    r.goal.clone()
                },
            )]
        } else {
            vec![]
        }
    };
    let inline = if research { "research" } else { "answer" };
    let (kind, offers) = match d.kind.as_str() {
        "config" | "supplement" | "status" | "reroute" => ("answer", d.offers.clone()),
        // the router's clarifying question (and its options) is Steve asking the chat: the host's
        // composer answers in its own words instead (it may still ask, as a sentence)
        "ask" => ("answer", d.offers.clone()),
        "research" if !research => ("answer", d.offers.clone()),
        "item" if !items => (inline, fallback_offer()),
        "offer"
            if !items && matches!(r.offer_reply, Some(crate::gateway::OfferReply::Take { .. })) =>
        {
            (inline, d.offers.clone())
        }
        _ => return d,
    };
    Decision {
        kind: kind.into(),
        guard: Some("guest"),
        offers,
    }
}

/// A chat only the owner reads: no tool-less answer there, Steve answers with its read-only tools at hand
/// (an answer could only say what it can't see; the run costs about the same). Decided by the user on
/// 2026-11-03 (`guard = "owner"`).
pub fn for_owner(d: Decision, owner: bool) -> Decision {
    if !owner || d.kind != "answer" {
        return d;
    }
    Decision {
        kind: "research".into(),
        guard: Some("owner"),
        ..d
    }
}

/// What the guards know besides the route and the text.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecideCtx {
    /// the message starts with “@Bot” naming an enabled bot
    pub named_bot: bool,
}

/// Words of a question (rule 4).
static QUESTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"怎么|为什么|为啥|是什么|是不是|有没有|讲一下|讲讲|介绍|解释|看一下|看下|查一下|查查",
    )
    .expect("valid regex")
});
/// Change verbs: a question with one of them is also a request (rule 4).
static CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"改|修|加|删|实现|重构|换成|发布|上线|写一份").expect("valid regex")
});

/// The model's “this is work” signals (rule 3). Message length (`long`) never forces an item split.
const WORK: [&str; 3] = ["explicit", "change", "deliverable"];
/// The model's signal that answering needs reading external/workspace/history context.
const LOOKUP: &str = "lookup";

/// A pure question: ends with ？/吗/呢 or asks with a question word, and asks for no change.
pub fn pure_question(text: &str) -> bool {
    let t = text.trim().trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '。' | '.' | '!' | '！' | '~' | '～')
    });
    let asks = t.ends_with(['？', '?', '吗', '呢']) || QUESTION.is_match(t);
    asks && !CHANGE.is_match(t)
}

/// Short conversational greetings or acknowledgements that need only one answer generation
/// and zero router calls.
static OBVIOUS_REPLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(谢谢|谢谢你|多谢|感谢|好的|好呀|好滴|你好|您好|嗨|哈喽|收到|明白|明白了|了解了|知道了|辛苦了|早安|早上好|晚安|拜拜|再见|不客气|太好了|赞|棒|hi|hello|hey|thanks|thank you|thx|ok|okay|got it|bye)[。！!，,～~\.\s]*$",
    )
    .expect("valid regex")
});

pub fn obvious_reply(text: &str, files: bool) -> bool {
    !files && OBVIOUS_REPLY.is_match(text.trim())
}

/// Deterministic preflight for requests that require machine/local-inspection tools (disk, files,
/// logs, processes, ports, shell commands), so a tool-less answer call is never used as a probe.
static MACHINE_TOOL_NOUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)磁盘|硬盘|剩余空间|磁盘空间|内存|CPU|进程|端口|日志|目录|本地文件|文件|代码库|仓库|系统状态|终端|命令行|shell|stdout|stderr|\b(ls|df|ps|grep|git\s+(status|log|diff))\b")
        .expect("valid regex")
});

static MACHINE_TOOL_VERB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)看下|看一下|看看|查下|查一下|查看|检查|跑下|跑一下|运行|执行|读一下|读下|列一下|列出|统计一下")
        .expect("valid regex")
});

pub fn needs_machine_tools(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && MACHINE_TOOL_NOUN.is_match(t) && MACHINE_TOOL_VERB.is_match(t)
}

/// Returns `true` when the router classified an owner `/a` message as needing a read-only
/// context lookup (`"lookup"` signal without any [`WORK`] signal such as `"change"`).
pub fn wants_lookup_research(r: &Route) -> bool {
    r.signals.iter().any(|s| s == LOOKUP) && !r.signals.iter().any(|s| WORK.contains(&s.as_str()))
}

/// The message starts with `@Bot` naming a Bot, so onboarding does not swallow it without consulting
/// the router. Plain-text phrasing or item numbers never trigger regex bypasses.
pub fn names_work(text: &str) -> bool {
    text.trim().starts_with('@')
}

/// Apply the guards in order. Router failures are returned as errors by [`crate::gateway::route`].
pub fn decide(r: &Route, text: &str, cx: DecideCtx) -> Decision {
    let model = r.kind.as_str();
    let d = |kind: &str, guard: Option<&'static str>| Decision {
        kind: kind.into(),
        guard: guard.filter(|_| kind != model),
        offers: r.offers.clone(),
    };
    let work = || {
        Offer::new(
            r.title.clone(),
            if r.goal.trim().is_empty() {
                r.title.clone()
            } else {
                r.goal.clone()
            },
        )
    };
    let work_offers = || {
        if r.tasks.len() > 1 {
            r.tasks.clone()
        } else if !r.offers.is_empty() {
            r.offers.clone()
        } else if !r.title.trim().is_empty() {
            vec![work()]
        } else {
            vec![]
        }
    };
    /* 1: “@Bot …” names who does it */
    if cx.named_bot {
        return d("item", Some("1"));
    }
    if model == "item" {
        /* 3: an item needs a work signal and confidence; otherwise answer inline with an offer */
        let worky = r.signals.iter().any(|s| WORK.contains(&s.as_str()));
        if !worky || r.confidence < 0.75 {
            return Decision {
                offers: work_offers(),
                ..d("research", Some("3"))
            };
        }
        /* 4: a pure question is answered here; the item the model saw becomes the offer */
        if pure_question(text) {
            return Decision {
                offers: work_offers(),
                ..d("research", Some("4"))
            };
        }
    }
    /* 5: an unsure supplement stays inline with a clickable offer rather than popping a 2-choice card */
    if model == "supplement" && r.confidence < steve_types::CONFIDENCE_AUTO_SUPPLEMENT {
        return Decision {
            offers: work_offers(),
            ..d("research", Some("5"))
        };
    }
    d(model, None)
}

/// Narrows a thread routing [`Decision`] to the action surface allowed inside a persistent owner
/// IM command scope (#1276, part of #1262).
///
/// Unlike [`for_guest`], external owner scopes continue permitting `item` (task creation enforces
/// `propose = true` when `external_or_unknown` is set). Never introduces regex overrides.
pub fn for_owner_command_scope(d: Decision, r: &Route, active_task_count: usize) -> Decision {
    match d.kind.as_str() {
        "answer" | "research" | "item" | "ask" | "status" => {
            if d.guard == Some("5") && active_task_count >= 2 {
                Decision {
                    kind: "ask".into(),
                    guard: Some("5"),
                    offers: d.offers,
                }
            } else {
                d
            }
        }
        "supplement" => {
            if active_task_count > 0 {
                d
            } else {
                let kind = if wants_lookup_research(r) {
                    "research"
                } else {
                    "answer"
                };
                Decision {
                    kind: kind.into(),
                    guard: Some("owner_scope"),
                    offers: vec![],
                }
            }
        }
        _ => Decision {
            kind: "answer".into(),
            guard: Some("owner_scope"),
            offers: vec![],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obvious_replies_and_machine_tool_preflight() {
        assert!(obvious_reply("谢谢", false));
        assert!(obvious_reply("谢谢！", false));
        assert!(obvious_reply("hello", false));
        assert!(!obvious_reply("谢谢", true));
        assert!(!obvious_reply("谢谢，顺便帮我改个按钮", false));
        assert!(needs_machine_tools("帮我看下磁盘还剩多少"));
        assert!(needs_machine_tools("看下我现在磁盘情况"));
        assert!(needs_machine_tools("查一下服务日志"));
        assert!(!needs_machine_tools("在吗"));
        assert!(!needs_machine_tools("谢谢"));
    }

    fn route(kind: &str, conf: f64, signals: &[&str]) -> Route {
        Route {
            kind: kind.into(),
            confidence: conf,
            signals: signals.iter().map(|s| s.to_string()).collect(),
            title: "标题".into(),
            goal: "目标".into(),
            item: Some("ST-3".into()),
            ..Route::default()
        }
    }
    fn go(kind: &str, conf: f64, signals: &[&str], text: &str) -> (String, Option<&'static str>) {
        let d = decide(&route(kind, conf, signals), text, DecideCtx::default());
        (d.kind, d.guard)
    }

    #[test]
    fn rule_1_a_named_bot_makes_an_item() {
        let at = DecideCtx { named_bot: true };
        let d = decide(&route("answer", 0.9, &[]), "@研究 查下价格", at);
        assert_eq!((d.kind.as_str(), d.guard), ("item", Some("1")));
        let d = decide(&route("item", 0.9, &["explicit"]), "@研究 查下价格", at);
        assert_eq!(
            (d.kind.as_str(), d.guard),
            ("item", None),
            "unchanged: no guard"
        );
        assert_eq!(
            go("answer", 0.9, &[], "@ 是什么符号"),
            ("answer".into(), None)
        );
    }

    #[test]
    fn model_supplement_and_long_signals_respect_no_regex_override() {
        /* Regression for B1: explicit-looking regex phrases must never hijack a model-routed supplement. */
        for t in [
            "补充给 ST-3：顺便跟进一下",
            "给 ST-3 补一条：不要建个事项，直接在这修",
            "ST-3 开了 issues，请给每个 issue 建一个事项",
        ] {
            assert_eq!(
                go("supplement", 0.95, &[], t),
                ("supplement".into(), None),
                "{t}"
            );
        }
        assert_eq!(
            go("research", 0.4, &[], "这个建个事项吧"),
            ("research".into(), None),
            "no EXPLICIT regex override on research"
        );
        assert_eq!(
            go("config", 0.9, &[], "以后都建个事项"),
            ("config".into(), None)
        );
        /* long signal alone never forces an item */
        let long_only = go("item", 0.95, &["long"], "这是一篇很长的背景资料");
        assert_eq!(long_only, ("research".into(), Some("3")));
    }

    #[test]
    fn rule_3_an_item_needs_a_work_signal_and_confidence() {
        let d1 = decide(
            &route("item", 0.9, &["vague"]),
            "事项页面信息太散了",
            DecideCtx::default(),
        );
        assert_eq!((d1.kind.as_str(), d1.guard), ("research", Some("3")));
        assert_eq!(d1.offers, vec![Offer::new("标题", "目标")]);
        let d2 = decide(
            &route("item", 0.6, &["change"]),
            "事项页面信息太散了",
            DecideCtx::default(),
        );
        assert_eq!((d2.kind.as_str(), d2.guard), ("research", Some("3")));
        assert_eq!(d2.offers, vec![Offer::new("标题", "目标")]);
        assert_eq!(
            go("item", 0.8, &["change"], "把菜单里的视觉规范页面删掉"),
            ("item".into(), None)
        );
        assert_eq!(
            go("item", 0.75, &["deliverable"], "先给我一个方案吧"),
            ("item".into(), None)
        );
    }

    #[test]
    fn rule_4_a_pure_question_is_researched() {
        let r = route("item", 0.95, &["deliverable"]);
        let d = decide(
            &r,
            "现在steve的知识系统是怎么运作的？给我讲一下",
            DecideCtx::default(),
        );
        assert_eq!((d.kind.as_str(), d.guard), ("research", Some("4")));
        assert_eq!(d.offers, vec![Offer::new("标题", "目标")]);
        for t in [
            "这对agent感知有影响吗？",
            "为什么这么慢",
            "看下st15这个评论信息",
            "这是什么呢",
            "你现在有能力维护代码了吗",
        ] {
            assert!(pure_question(t), "{t}");
        }
        for t in [
            "帮我把 X 改成 Y",
            "为什么不能删？修一下",
            "怎么设计和实现，先写一份方案",
            "把菜单删掉",
            "steve 现在不会给事项关联项目，这与预期不符",
        ] {
            assert!(!pure_question(t), "{t}");
        }
        assert_eq!(
            go("item", 0.95, &["change"], "帮我把 X 改成 Y"),
            ("item".into(), None)
        );
        /* research stays research */
        assert_eq!(
            go("research", 0.5, &[], "为什么"),
            ("research".into(), None)
        );
    }

    #[test]
    fn rule_5_an_unsure_supplement_answers_inline_with_an_offer() {
        let d = decide(
            &route("supplement", 0.6, &[]),
            "先别改列表页",
            DecideCtx::default(),
        );
        assert_eq!((d.kind.as_str(), d.guard), ("research", Some("5")));
        assert_eq!(d.offers, vec![Offer::new("标题", "目标")]);
        assert_eq!(
            go("supplement", 0.85, &[], "先别改列表页"),
            ("supplement".into(), None)
        );
        /* Even an id with explicit-looking wording cannot override the router's uncertainty. */
        for t in [
            "追加到 ST-3：统计按小时",
            "这个也给st3加上",
            "#st-3 再补一条",
        ] {
            assert_eq!(
                go("supplement", 0.5, &[], t),
                ("research".into(), Some("5")),
                "{t}"
            );
        }
        for t in ["追加到 ST-30", "追加到 ST-4", "TEST-3 那边也改"] {
            assert_eq!(go("supplement", 0.5, &[], t).0, "research", "{t}");
        }
    }

    #[test]
    fn other_kinds_pass_through() {
        for k in ["answer", "research", "ask", "status", "config", "reroute"] {
            assert_eq!(go(k, 0.5, &[], "随便说说"), (k.into(), None));
        }
    }

    #[test]
    fn guest_conversations_never_configure_or_talk_to_items() {
        for k in ["config", "supplement", "status", "reroute"] {
            let r = route(k, 0.9, &["question"]);
            let d = for_guest(decide(&r, "x", DecideCtx::default()), &r, true, true);
            assert_eq!(d.kind, "answer", "{k}");
            assert_eq!(d.guard, Some("guest"));
        }
    }

    #[test]
    fn guest_conversations_never_get_the_routers_question() {
        let r = route("ask", 0.9, &["question"]);
        let d = for_guest(decide(&r, "x", DecideCtx::default()), &r, true, true);
        assert_eq!(d.kind, "answer");
        assert_eq!(d.guard, Some("guest"));
    }

    #[test]
    fn the_owners_chat_answers_with_tools() {
        let r = route("answer", 0.9, &[]);
        let d = decide(&r, "你能看见我电脑在干嘛吗", DecideCtx::default());
        assert_eq!(for_owner(d.clone(), true).kind, "research");
        assert_eq!(for_owner(d.clone(), true).guard, Some("owner"));
        assert_eq!(for_owner(d, false).kind, "answer");
        let item = decide(
            &route("item", 0.9, &["explicit"]),
            "建个事项",
            DecideCtx::default(),
        );
        assert_eq!(for_owner(item, true).kind, "item");
    }

    #[test]
    fn guest_items_and_research_follow_the_host() {
        let mut r = route("item", 0.95, &["explicit", "change"]);
        r.title = "修评论排版".into();
        r.goal = "评论支持 markdown".into();
        let d = decide(&r, "把评论排版修一下", DecideCtx::default());
        assert_eq!(d.kind, "item");
        // allowed: unchanged
        assert_eq!(for_guest(d.clone(), &r, true, true).kind, "item");
        // no items: answered in place (research when allowed), the work offered instead
        let g = for_guest(d.clone(), &r, true, false);
        assert_eq!(g.kind, "research");
        assert_eq!(
            g.offers.first().map(|o| o.title.as_str()),
            Some("修评论排版")
        );
        let g = for_guest(d, &r, false, false);
        assert_eq!(g.kind, "answer");
        let rr = route("research", 0.9, &["lookup"]);
        let d = decide(&rr, "看一下", DecideCtx::default());
        assert_eq!(for_guest(d.clone(), &rr, false, false).kind, "answer");
        assert_eq!(for_guest(d, &rr, true, false).kind, "research");
    }

    #[test]
    fn wants_lookup_research_requires_lookup_without_work_signals() {
        assert!(wants_lookup_research(&route("answer", 0.9, &["lookup"])));
        assert!(wants_lookup_research(&route(
            "answer",
            0.9,
            &["question", "lookup"]
        )));
        assert!(!wants_lookup_research(&route("answer", 0.9, &["question"])));
        assert!(!wants_lookup_research(&route("answer", 0.9, &[])));
        for work_signal in WORK {
            assert!(
                !wants_lookup_research(&route("answer", 0.9, &["lookup", work_signal])),
                "work signal {work_signal:?} must prevent lookup research upgrade"
            );
        }
    }

    #[test]
    fn for_owner_command_scope_table_driven_and_keeps_for_guest_unchanged() {
        // External owner scopes permit `item` (propose gating is applied downstream by tool_scope).
        let item_route = route("item", 0.92, &["explicit"]);
        let item_base = decide(&item_route, "帮我重构发布脚本", DecideCtx::default());
        assert_eq!(item_base.kind, "item");
        assert_eq!(
            for_owner_command_scope(item_base.clone(), &item_route, 0).kind,
            "item"
        );
        assert_eq!(
            for_guest(item_base, &item_route, true, false).kind,
            "research",
            "for_guest restriction must remain unchanged"
        );

        // `supplement` with high confidence is preserved only when active_task_count > 0.
        let sup_hi = route("supplement", steve_types::CONFIDENCE_AUTO_SUPPLEMENT, &[]);
        let sup_hi_base = decide(&sup_hi, "补充给 ST-3：记得加指标", DecideCtx::default());
        assert_eq!(sup_hi_base.kind, "supplement");
        assert_eq!(
            for_owner_command_scope(sup_hi_base.clone(), &sup_hi, 1).kind,
            "supplement"
        );
        let sup_zero = for_owner_command_scope(sup_hi_base, &sup_hi, 0);
        assert_eq!(
            (sup_zero.kind.as_str(), sup_zero.guard),
            ("answer", Some("owner_scope"))
        );

        let sup_zero_lookup = route(
            "supplement",
            steve_types::CONFIDENCE_AUTO_SUPPLEMENT,
            &["lookup"],
        );
        let sup_zero_lookup_base =
            decide(&sup_zero_lookup, "查下刚才那个日志", DecideCtx::default());
        let sup_zero_lookup_out =
            for_owner_command_scope(sup_zero_lookup_base, &sup_zero_lookup, 0);
        assert_eq!(
            (sup_zero_lookup_out.kind.as_str(), sup_zero_lookup_out.guard),
            ("research", Some("owner_scope"))
        );

        // Rule 5 (< CONFIDENCE_AUTO_SUPPLEMENT) stays research for 0..=1 tasks, becomes ask for >= 2.
        let sup_low = route("supplement", 0.65, &[]);
        let sup_low_base = decide(&sup_low, "那个也改一下", DecideCtx::default());
        assert_eq!(
            (sup_low_base.kind.as_str(), sup_low_base.guard),
            ("research", Some("5"))
        );
        for n in [0usize, 1usize] {
            let out = for_owner_command_scope(sup_low_base.clone(), &sup_low, n);
            assert_eq!((out.kind.as_str(), out.guard), ("research", Some("5")));
            assert!(!out.offers.is_empty());
        }
        let ask_out = for_owner_command_scope(sup_low_base, &sup_low, 2);
        assert_eq!((ask_out.kind.as_str(), ask_out.guard), ("ask", Some("5")));

        // `config`, `reroute`, `offer` narrow to `answer` with `guard = Some("owner_scope")`.
        for kind in ["config", "reroute", "offer"] {
            let r = route(kind, 0.95, &[]);
            let base = Decision {
                kind: kind.into(),
                guard: None,
                offers: vec![],
            };
            let out = for_owner_command_scope(base, &r, 1);
            assert_eq!(
                (out.kind.as_str(), out.guard),
                ("answer", Some("owner_scope")),
                "kind={kind}"
            );
        }

        // `answer`, `research`, `ask`, `status` pass through intact; no EXPLICIT regex override.
        for kind in ["answer", "research", "ask", "status"] {
            let r = route(kind, 0.4, &[]);
            let base = decide(&r, "这个建个事项吧", DecideCtx::default());
            let out = for_owner_command_scope(base, &r, 1);
            assert_eq!(out.kind, kind, "kind={kind} must stay unchanged");
        }
    }
}
