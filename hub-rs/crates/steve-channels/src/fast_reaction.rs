//! Zero-LLM, deterministic instant acknowledgment reaction classification (#1266, part of #1262).
//!
//! Maps raw inbound message text to one of the six platform-neutral [`ReactionIntent`] values for
//! purely cosmetic acknowledgment emojis. Never calls a model, never modifies or filters message
//! text, and never carries authorization, routing, or disclosure meaning.

use steve_types::ReactionIntent;

/// Maximum UTF-8 byte prefix inspected during classification so arbitrarily large messages stay
/// strictly O(1) without allocating full lowercased copies.
const MAX_CLASSIFY_BYTES: usize = 512;

/// Leading slash control commands that always map to [`ReactionIntent::Action`].
const CONTROL_COMMANDS: &[&str] = &["/new", "/clear", "/task", "/reset", "/stop", "/cancel"];

const QUESTIONING_CJK: &[&str] = &[
    "不符合预期",
    "不太对",
    "不对劲",
    "不对",
    "不行",
    "不可以",
    "不同意",
    "不赞同",
    "不赞成",
    "不通过",
    "不建议",
    "不要改",
    "不要修改",
    "别改",
    "别删",
    "别合并",
    "别部署",
    "怎么还是",
    "为啥还是",
    "没生效",
    "不管用",
    "搞错了",
    "确定吗",
    "真的吗",
    "奇怪",
    "疑惑",
    "怀疑",
    "存疑",
];

const QUESTIONING_ASCII_PHRASES: &[&str] = &[
    "not ok",
    "not good",
    "not lgtm",
    "don't agree",
    "do not approve",
    "don't",
    "do not",
    "not expected",
    "does not look right",
    "doesn't look right",
    "not right",
    "looks wrong",
    "something is wrong",
    "are you sure",
    "wait a second",
    "still failing",
    "still broken",
    "does not work",
    "doesn't work",
];

const QUESTIONING_ASCII_WORDS: &[&str] = &[
    "unexpected",
    "wrong",
    "hmm",
    "weird",
    "strange",
    "doubt",
    "confused",
];

const INSPECT_CJK: &[&str] = &[
    "看一下",
    "看下",
    "看看",
    "查一下",
    "查下",
    "检查",
    "查询",
    "确认一下",
    "确认下",
    "搜索",
    "总结",
    "梳理",
    "汇总",
    "分析",
    "排查",
    "对比",
    "为什么",
    "为啥",
    "怎么回事",
    "什么原因",
    "进展",
    "状态",
];

const INSPECT_ASCII_WORDS: &[&str] = &[
    "inspect",
    "check",
    "look",
    "search",
    "find",
    "summarize",
    "summary",
    "explain",
    "review",
    "status",
    "list",
    "show",
    "compare",
    "analyze",
    "analyse",
    "diagnose",
    "debug",
    "why",
];

const ACTION_CJK: &[&str] = &[
    "修改",
    "改一下",
    "改下",
    "改为",
    "改成",
    "更改",
    "修复",
    "修一下",
    "修下",
    "修正",
    "补一下",
    "补上",
    "加上",
    "添加",
    "新增",
    "创建",
    "新建",
    "实现",
    "开发",
    "重构",
    "优化",
    "删除",
    "删掉",
    "移除",
    "清理",
    "回收",
    "更新",
    "升级",
    "合入",
    "合并",
    "回滚",
    "提交",
    "推送",
    "发布",
    "上线",
    "部署",
    "运行",
    "执行",
    "重跑",
    "发送",
    "发给",
    "告诉",
    "回复一下",
    "安排",
    "处理一下",
    "帮我写",
    "写一个",
    "生成",
];

const ACTION_ASCII_WORDS: &[&str] = &[
    "fix",
    "edit",
    "change",
    "update",
    "upgrade",
    "add",
    "create",
    "implement",
    "build",
    "refactor",
    "optimize",
    "delete",
    "remove",
    "clean",
    "reclaim",
    "merge",
    "revert",
    "commit",
    "push",
    "deploy",
    "release",
    "run",
    "execute",
    "rerun",
    "send",
    "write",
    "generate",
    "apply",
];

const THANKS_CJK: &[&str] = &[
    "谢谢",
    "多谢",
    "感谢",
    "辛苦了",
    "辛苦",
    "太棒了",
    "干得好",
    "给力",
    "点赞",
    "赞",
];

const THANKS_ASCII_PHRASES: &[&str] = &["great job", "nice work", "well done"];

const THANKS_ASCII_WORDS: &[&str] = &[
    "thanks",
    "thank",
    "thx",
    "ty",
    "appreciate",
    "appreciated",
    "awesome",
    "cheers",
];

const APPROVE_CJK: &[&str] = &[
    "可以",
    "好的",
    "好呀",
    "好哒",
    "行吧",
    "行啊",
    "没问题",
    "同意",
    "批准",
    "通过",
    "确认",
    "就这么办",
    "照这个做",
];

const APPROVE_EXACT: &[&str] = &["好", "行", "+1", "👍"];

const APPROVE_ASCII_PHRASES: &[&str] = &["looks good", "sounds good", "go ahead", "ship it"];

const APPROVE_ASCII_WORDS: &[&str] = &[
    "ok", "okay", "lgtm", "approve", "approved", "agree", "agreed", "sure", "yes", "yep", "yeah",
];

const GREETING_CJK: &[&str] = &[
    "你好",
    "您好",
    "嗨",
    "哈喽",
    "早安",
    "早上好",
    "上午好",
    "中午好",
    "下午好",
    "晚上好",
    "在吗",
];

const GREETING_ASCII_PHRASES: &[&str] = &["good morning", "good afternoon", "good evening"];

const GREETING_ASCII_WORDS: &[&str] = &["hello", "hi", "hey", "yo", "howdy", "morning"];

/// Deterministically selects a cosmetic [`ReactionIntent`] for `text`.
///
/// Priority:
/// 1. Blank or punctuation-only input defaults to [`ReactionIntent::Inspect`].
/// 2. Leading slash control commands map to [`ReactionIntent::Action`].
/// 3. Explicit doubts or disagreement map to [`ReactionIntent::Questioning`].
/// 4. Explicit edit/execution requests map to [`ReactionIntent::Action`]; pure inspection cues or
///    questions map to [`ReactionIntent::Inspect`].
/// 5. Standalone gratitude, approval, and greeting map to `Thanks`, `Approve`, and `Greeting`.
/// 6. Any remaining input defaults to [`ReactionIntent::Inspect`].
pub fn pick(text: &str) -> ReactionIntent {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ReactionIntent::Inspect;
    }
    let end = trimmed.floor_char_boundary(MAX_CLASSIFY_BYTES.min(trimmed.len()));
    let slice = strip_leading_mentions(&trimmed[..end]);
    if slice.is_empty() {
        return ReactionIntent::Inspect;
    }
    let lower = slice.to_ascii_lowercase();

    if starts_with_control_command(&lower) {
        return ReactionIntent::Action;
    }
    if matches_any_sub(&lower, APPROVE_EXACT) && is_exact_token(&lower, APPROVE_EXACT) {
        return ReactionIntent::Approve;
    }
    if !slice.chars().any(char::is_alphanumeric) {
        return ReactionIntent::Inspect;
    }
    if matches_any_sub(&lower, QUESTIONING_CJK)
        || matches_any_ascii_phrase(&lower, QUESTIONING_ASCII_PHRASES)
        || matches_any_ascii_word(&lower, QUESTIONING_ASCII_WORDS)
    {
        return ReactionIntent::Questioning;
    }
    let has_action =
        matches_any_sub(&lower, ACTION_CJK) || matches_any_ascii_word(&lower, ACTION_ASCII_WORDS);
    let has_inspect =
        matches_any_sub(&lower, INSPECT_CJK) || matches_any_ascii_word(&lower, INSPECT_ASCII_WORDS);
    if has_inspect && !has_action {
        return ReactionIntent::Inspect;
    }
    if has_action {
        return ReactionIntent::Action;
    }
    if lower.contains('?') || lower.contains('？') {
        return ReactionIntent::Inspect;
    }
    if matches_any_sub(&lower, THANKS_CJK)
        || matches_any_ascii_phrase(&lower, THANKS_ASCII_PHRASES)
        || matches_any_ascii_word(&lower, THANKS_ASCII_WORDS)
    {
        return ReactionIntent::Thanks;
    }
    if matches_any_sub(&lower, APPROVE_CJK)
        || matches_any_ascii_phrase(&lower, APPROVE_ASCII_PHRASES)
        || matches_any_ascii_word(&lower, APPROVE_ASCII_WORDS)
    {
        return ReactionIntent::Approve;
    }
    if contains_greeting_cjk(&lower)
        || matches_any_ascii_phrase(&lower, GREETING_ASCII_PHRASES)
        || matches_any_ascii_word(&lower, GREETING_ASCII_WORDS)
    {
        return ReactionIntent::Greeting;
    }
    ReactionIntent::Inspect
}

fn strip_leading_mentions(mut s: &str) -> &str {
    while let Some(rest) = s.strip_prefix('@') {
        match rest.find(char::is_whitespace) {
            Some(ws_idx) => s = rest[ws_idx..].trim_start(),
            None => return "",
        }
    }
    s
}

fn contains_greeting_cjk(haystack: &str) -> bool {
    GREETING_CJK.iter().any(|&needle| {
        if needle != "你好" {
            return haystack.contains(needle);
        }
        let mut offset = 0;
        while let Some(rel) = haystack[offset..].find(needle) {
            let after = offset + rel + needle.len();
            if !haystack[after..].starts_with('像') {
                return true;
            }
            offset = after;
        }
        false
    })
}

fn starts_with_control_command(lower: &str) -> bool {
    CONTROL_COMMANDS.iter().any(|cmd| {
        lower
            .strip_prefix(cmd)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })
}

fn is_exact_token(lower: &str, candidates: &[&str]) -> bool {
    let stripped = lower.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '.' | '!' | ',' | '~' | '。' | '！' | '，' | '～')
    });
    candidates.contains(&stripped)
}

fn matches_any_sub(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn matches_any_ascii_word(haystack: &str, words: &[&str]) -> bool {
    words
        .iter()
        .any(|word| contains_ascii_bounded(haystack, word))
}

fn matches_any_ascii_phrase(haystack: &str, phrases: &[&str]) -> bool {
    phrases
        .iter()
        .any(|phrase| contains_ascii_bounded(haystack, phrase))
}

fn is_ascii_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_ascii_bounded(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + nlen;
        let left_ok = start == 0 || !is_ascii_ident_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ascii_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < bytes.len() && !haystack.is_char_boundary(offset) {
            offset += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_all_six_reaction_intents_in_zh_and_en() {
        let cases = [
            // Inspect
            ("为什么刚才构建超时了？", ReactionIntent::Inspect),
            ("帮我看下昨天的日志状态", ReactionIntent::Inspect),
            (
                "Can you inspect and summarize the latest diff",
                ReactionIntent::Inspect,
            ),
            ("今天还有会吗？", ReactionIntent::Inspect),
            // Action
            ("修一下这个编译报错", ReactionIntent::Action),
            ("帮我看下并修复这个空指针问题", ReactionIntent::Action),
            ("Please deploy the build to staging", ReactionIntent::Action),
            ("/new", ReactionIntent::Action),
            ("/clear", ReactionIntent::Action),
            ("/task check the CI logs", ReactionIntent::Action),
            // Questioning
            ("这个结果不符合预期", ReactionIntent::Questioning),
            ("不对，刚才改完没生效", ReactionIntent::Questioning),
            ("不行，这样会丢数据", ReactionIntent::Questioning),
            (
                "Wait a second, it is still failing",
                ReactionIntent::Questioning,
            ),
            ("That looks wrong", ReactionIntent::Questioning),
            // Approve
            ("可以", ReactionIntent::Approve),
            ("好！", ReactionIntent::Approve),
            ("行。", ReactionIntent::Approve),
            ("没问题，照这个做", ReactionIntent::Approve),
            ("LGTM", ReactionIntent::Approve),
            ("Sounds good, ship it!", ReactionIntent::Approve),
            ("+1", ReactionIntent::Approve),
            ("👍", ReactionIntent::Approve),
            // Thanks
            ("谢谢！", ReactionIntent::Thanks),
            ("辛苦了", ReactionIntent::Thanks),
            ("Thanks a lot!", ReactionIntent::Thanks),
            ("Great job, appreciate it", ReactionIntent::Thanks),
            // Greeting
            ("你好", ReactionIntent::Greeting),
            ("早上好！", ReactionIntent::Greeting),
            ("Hey there", ReactionIntent::Greeting),
            ("Good morning", ReactionIntent::Greeting),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (input, expected) in cases {
            let actual = pick(input);
            assert_eq!(actual, expected, "input={input:?}");
            assert_eq!(pick(input), actual, "pick must be deterministic");
            seen.insert(actual);
        }
        assert_eq!(seen.len(), ReactionIntent::ALL.len());
    }

    #[test]
    fn avoids_ascii_and_cjk_substring_false_positives() {
        assert_eq!(pick("好的，帮我修一下这个 bug"), ReactionIntent::Action);
        assert_eq!(pick("谢谢，顺便看下日志"), ReactionIntent::Inspect);
        assert_eq!(pick("你好，改一下超时配置"), ReactionIntent::Action);
        assert_eq!(pick("this book has an address"), ReactionIntent::Inspect);
        assert_eq!(pick("prefix description"), ReactionIntent::Inspect);
        assert_eq!(pick("银行账户说明"), ReactionIntent::Inspect);
        // P2-4: leading @mentions, negation guards, and ambiguous CJK phrases.
        assert_eq!(pick("@steve /new"), ReactionIntent::Action);
        assert_eq!(pick("@alice @bob LGTM"), ReactionIntent::Approve);
        assert_eq!(pick("@steve"), ReactionIntent::Inspect);
        assert_eq!(pick("不赞同这个方案"), ReactionIntent::Questioning);
        assert_eq!(pick("不赞成现在发布"), ReactionIntent::Questioning);
        assert_eq!(pick("不要改这个接口"), ReactionIntent::Questioning);
        assert_eq!(pick("不要修改线上配置"), ReactionIntent::Questioning);
        assert_eq!(pick("别删那张表"), ReactionIntent::Questioning);
        assert_eq!(pick("别合并这个 PR"), ReactionIntent::Questioning);
        assert_eq!(pick("别部署"), ReactionIntent::Questioning);
        assert_eq!(pick("not ok with this"), ReactionIntent::Questioning);
        assert_eq!(pick("not good yet"), ReactionIntent::Questioning);
        assert_eq!(pick("not lgtm"), ReactionIntent::Questioning);
        assert_eq!(pick("don't agree"), ReactionIntent::Questioning);
        assert_eq!(pick("do not approve"), ReactionIntent::Questioning);
        assert_eq!(pick("don't merge this"), ReactionIntent::Questioning);
        assert_eq!(pick("do not deploy yet"), ReactionIntent::Questioning);
        assert_eq!(pick("帮我确认一下"), ReactionIntent::Inspect);
        assert_eq!(pick("你好像漏了一条"), ReactionIntent::Inspect);
        assert_eq!(pick("你好，早上好"), ReactionIntent::Greeting);
    }

    #[test]
    fn empty_punctuation_and_long_multibyte_unicode_default_safely() {
        for input in ["", "   \n\t  ", "...", "！？。——", "🚀🎉✨"] {
            assert_eq!(pick(input), ReactionIntent::Inspect, "input={input:?}");
        }
        // Force the 512-byte slice cap inside multi-byte CJK and 4-byte emoji sequences.
        let long_cjk = "测".repeat(400);
        let long_emoji = format!("{}a", "🧪".repeat(200));
        let long_tail_action = format!("{} fix it", "x".repeat(MAX_CLASSIFY_BYTES + 16));
        assert_eq!(pick(&long_cjk), ReactionIntent::Inspect);
        assert_eq!(pick(&long_emoji), ReactionIntent::Inspect);
        assert_eq!(pick(&long_tail_action), ReactionIntent::Inspect);
    }
}
