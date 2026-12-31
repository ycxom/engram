//! Local, deterministic cues for one speaker's turn. A missing subject is left
//! for the caller to resolve within the conversation, never guessed here.
use super::super::{normalized_content, tokenize};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

#[derive(Debug, Clone)]
pub(super) struct Signal {
    pub title: String,
    pub kind: &'static str,
    pub status: &'static str,
    pub emotion: Option<&'static str>,
    pub key: Option<String>,
    pub polarity: i8,
    pub correction: bool,
    pub recurrence: bool,
    pub temporary_choice: bool,
}

// All patterns are static. In particular no user text becomes a regex.
macro_rules! re {
    ($pattern:expr) => {{
        static RULE: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
        &*RULE
    }};
}

fn unasserted(s: &str) -> bool {
    s.is_empty()
        || s.contains(['?', '“', '”', '「', '」', '"', '`'])
        || re!(concat!(
            r"^(?:>|'|假如|如果|假设|要是|比如|例如|帮我|请|你说|你觉得|你喜欢|你应该|你可以|他|她|别人|听说|据说|能不能|为什么|怎么|是不是|难道|",
            r"(?:if|suppose|imagine|please|can|could|would|do|did|why|how|what|when|who|he|she|they|you|example)\b)|",
            r"[吗么]$|(?:说|问|转发|引用|举例|示例|原话|台词)[:,]|(?:朋友|同事|小伙伴|别人|有人)说|说我(?:喜欢|不喜欢|偏好)|",
            r"\b(?:said|says|told me|asked|quote|for example|just kidding|yeah right|sarcasm|as if)\b|",
            r"反讽|反话|讽刺|开玩笑|才怪|个鬼|呵呵|阴阳怪气|可真(?:喜欢|爱)|可太喜欢|🙄|/s$"
        )).is_match(s)
}

fn hedged(s: &str) -> bool {
    re!(r"好像|没准|似乎|可能|大概|推测|也许|估计|不确定|据说|听说|我猜|\b(?:seems?|might|maybe|probably|perhaps|apparently|i guess|not sure|i heard)\b").is_match(s)
}

pub(super) fn uncertain(text: &str) -> bool {
    let s = normalized_content(text);
    unasserted(trim(&s)) || hedged(&s)
}

fn emotion(s: &str) -> Option<&'static str> {
    // The last expressed feeling wins, including a negation of an earlier one.
    let cue = re!(concat!(
        r"(?P<sad>不开心|不高兴|难过|伤心|失落|沮丧|委屈|想哭|😢|😭|\b(?:unhappy|sad|upset|depressed|disappointed|not happy)\b)|",
        r"(?P<anxious>焦虑|紧张|担心|不安|压力很大|\b(?:anxious|nervous|worried|stressed)\b)|",
        r"(?P<fear>害怕|恐惧|吓死|\b(?:afraid|scared|terrified)\b)|",
        r"(?P<angry>生气|气死|愤怒|火大|😡|\b(?:angry|furious|mad)\b)|",
        r"(?P<frustrated>烦死|烦躁|好烦|很烦|心烦|崩溃了|无语|抓狂|\b(?:frustrated|annoyed)\b)|",
        r"(?P<tired>好累|很累|累死|疲惫|疲倦|\b(?:tired|exhausted|burnt out)\b)|",
        r"(?P<relieved>松了?一口气|松了?口气|放心了|如释重负|\b(?:relieved|relief)\b)|",
        r"(?P<happy>开心|高兴|兴奋|太棒|太好了|好耶|快乐|🥳|😊|\b(?:happy|excited|thrilled|delighted)\b)"
    ));
    let found = cue.captures_iter(s).last()?;
    let before = &s[..found.get(0)?.start()];
    if re!(r"(?:不再|没那么|并不|不|没有|not |no longer )$").is_match(before) {
        return None;
    }
    if &found[0] == "崩溃了"
        && !before.ends_with(['我', '要', '快', '真', '都'])
        && !before.is_empty()
    {
        return None; // An application crash is not an emotional breakdown.
    }
    [
        ("sad", "sadness"),
        ("anxious", "anxiety"),
        ("fear", "fear"),
        ("angry", "anger"),
        ("frustrated", "frustration"),
        ("tired", "fatigue"),
        ("relieved", "relief"),
        ("happy", "joy"),
    ]
    .into_iter()
    .find_map(|(name, label)| found.name(name).map(|_| label))
}

fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ",.。!;:、~".contains(c))
}

fn temporary(s: &str) -> bool {
    re!(r"今天|今晚|这次|这回|这几天|暂时|临时|一时|此刻|这会儿|\b(?:today|tonight|this time|for now|at the moment|temporarily|just this once)\b").is_match(s)
}

fn preference(s: &str, out: &mut Signal) -> bool {
    // Anchor at the speaker or an omitted Chinese subject. A mention such as
    // “我朋友喜欢咖啡” must never change the speaker's preference for coffee.
    let rule = re!(concat!(
        r"^(?:(?:我|自己|现在|目前|一直|平时|通常|其实|还是|以后|从今以后|之前|以前|原来|最近|真的|确实|比较|特别|非常|更|最|很|也|但(?:是)?|而是|已经|改成|反而)\s*)*",
        r"(?:(?P<scope>(?:在|做|写)?[\p{Han}a-z0-9_.+# -]{0,20}?(?:项目|工作|开发|编程|写代码|写文档|聊天|回复|回答)(?:中|里|上|时|的时候|方面)?|(?:at work|when coding|(?:for|in) (?:this |the )?project))\s*我?更?)?",
        r"(?:but |actually |now |usually |always |really |still |i |personally |generally |nowadays |much )*",
        r"(?P<neg>不再|再也不|不太|并不|没那么|不怎么|不|(?:don't|do not|no longer|never|don't really) )?",
        r"(?:(?P<avoid>讨厌|反感|厌恶|不爱|排斥|hate |dislike |avoid )|",
        r"(?P<like>喜欢|偏爱|偏好(?:是)?|习惯于?|爱喝|爱吃|爱用|爱看|钟爱|prefer |like |love |enjoy )|",
        r"(?P<habit>喝|吃|使用|用|drink |eat |use ))\s*(?P<object>.*)$"
    ));
    let mut previous = None;
    let scoped = re!(r"(项目[中里]?|工作时|开发时|编程时|at work|when coding|project),\s*")
        .replace(s, "$1 ");
    for part in scoped.split([',', '。', ';', '!', ':']) {
        let part = trim(part);
        let Some(c) = rule.captures(part) else {
            continue;
        };
        if c.name("scope").is_some_and(|scope| {
            re!(r"朋友|同事|同学|老板|客户|别人|她|他|你").is_match(scope.as_str())
        }) {
            continue;
        }
        if c.name("habit").is_some()
            && !re!(r"一直|平时|通常|以后|不再|再也不|不喝|不吃|\b(?:always|usually|no longer|anymore|don't drink|don't eat)\b").is_match(part)
        {
            continue;
        }
        if c.name("neg").is_some() && c.name("avoid").is_some() {
            continue; // “不讨厌” is not an endorsement.
        }
        let object = c.name("object").unwrap().as_str();
        let object =
            re!(r"^(?:喝|吃|使用|用|看|(?:to )?(?:drink|eat|use) |(?:drinking|eating|using) )\s*")
                .replace(object, "");
        let value = trim(&object).trim_end_matches(['了', '啊', '呢', '呀']);
        let value = value.strip_suffix(" anymore").unwrap_or(value).trim();
        let value = if value.is_empty() {
            let Some(old) = previous.as_deref() else {
                continue;
            };
            old
        } else {
            value
        };
        if value.chars().count() > 64 || vague(value) || value.starts_with(['的', '是']) {
            continue;
        }
        let scope = c.name("scope").map_or("", |m| {
            m.as_str()
                .trim_start_matches('在')
                .trim_end_matches(['里', '中', '时'])
                .trim()
        });
        let subject = if scope.is_empty() {
            value.to_owned()
        } else {
            format!("{scope} {value}")
        };
        let negative = c.name("neg").is_some() || c.name("avoid").is_some();
        out.correction |= negative && part.ends_with('了');
        out.correction |=
            previous.is_some() && re!(r"现在|目前|不再|改成|而是|\bnow\b").is_match(part);
        previous = Some(value.to_owned());
        if re!(r"^(?:我)?(?:以前|之前|原来|曾经)").is_match(part) {
            continue;
        }
        out.kind = "preference";
        out.title = subject.clone();
        let key = match subject.as_str() {
            "coffee" => "咖啡",
            "tea" => "茶",
            _ => &subject,
        };
        out.key = Some(format!("preference:{key}"));
        out.polarity = if negative { -1 } else { 1 };
    }
    out.key.is_some()
}

fn fact(s: &str, out: &mut Signal) -> bool {
    let rule = re!(concat!(
        r"^(?:我)?(?:现在|目前|一直|已经|其实|现在我|现在的|now |actually )?",
        r"(?:(?P<name>我叫|我的名字是|名字叫|我的昵称是|my name is )|",
        r"(?P<home>住在|现居(?:在)?|定居在|搬到|搬去|常住在?|i (?:now )?(?:live in|moved to) )|",
        r"(?P<birthday>我的生日是|生日是|my birthday is )|(?P<timezone>我的时区是|时区是|my time zone is )|",
        r"(?P<job>我的职业是|职业是|从事|是一名|i work as (?:a |an )?))(?P<value>.+)$"
    ));
    let Some(c) = rule.captures(s) else {
        return false;
    };
    let value = trim(&c["value"]).trim_end_matches('了');
    if value.is_empty()
        || value.chars().count() > 40
        || value.starts_with(['不', '没', '他', '她', '你', '了'])
    {
        return false;
    }
    let field = ["name", "home", "birthday", "timezone", "job"]
        .into_iter()
        .find(|k| c.name(k).is_some())
        .unwrap();
    out.kind = "fact";
    out.title = s.to_owned();
    out.key = Some(format!("fact:{field}"));
    out.correction |= re!(r"搬到|搬去|现在|\b(?:moved to|now)\b").is_match(s);
    true
}

fn experience(s: &str, out: &mut Signal) -> bool {
    let lesson = re!(
        r"^(?:我)?(?:终于|这次|上次|这回)?(?:学到(?:了)?|学会了|得到的教训是|经验是|经验告诉我|总结一下|i (?:learned|learnt)(?: that)? |lesson learned)[:, ]*"
    );
    let effect = re!(concat!(
        r"(?P<bad>没有效果|没效果|没有用|没用|无效|行不通|不管用|不好用|不起作用|不奏效|不靠谱|没能解决|不能解决|不应该|不建议|最好不要|\b(?:didn't work|doesn't work|did not work|failed to help|was useless|should not|shouldn't)\b)|",
        r"(?P<good>有效果|有效|有用|好用|管用|很有帮助|起作用|奏效|能解决|可以解决|解决了我的|应该|最好先|\b(?:works well|worked well|worked$|helped|was useful|should)\b)"
    ));
    let effect_match = effect.captures(s);
    if !lesson.is_match(s)
        && (effect_match.is_none()
            || re!(r"^(?:我应该|应该|i should |should )|应该(?:可以|会|能|是|已经)").is_match(s))
    {
        return false;
    }
    let subject = lesson.replace(s, "");
    let subject =
        re!(r"^(?:(?:我)?发现|i (?:discovered|found out)(?: that)? )[:, ]*").replace(&subject, "");
    let method = effect.replace(&subject, " ");
    let method = re!(
        r"(?:上次|这次|果然|确实|真的|完全|还是|非常|根本|很|了|\b(?:really|actually|finally)\b)"
    )
    .replace_all(&method, "");
    let method = normalized_content(trim(&method));
    if method.chars().count() > 96 || vague(&method) {
        return false;
    }
    out.title = trim(&subject).to_owned();
    out.kind = "experience";
    out.key = Some(format!("experience:{method}"));
    out.polarity = effect_match.map_or(0, |c| if c.name("bad").is_some() { -1 } else { 1 });
    out.status = "resolved";
    true
}

fn status(s: &str) -> Option<&'static str> {
    // Consume negated completions before positive markers. The last explicit
    // transition is authoritative in e.g. “修好了，但又坏了”.
    let transitions = re!(concat!(
        r"(?P<open>(?:还|并|仍然)?(?:没有?|尚未|未|不)(?:能|有|被|完全)?(?:弄好|搞定|解决|完成|修好|修复|结束|取消|恢复|正常|成功)|",
        r"\b(?:not|never|haven't|hasn't|didn't|couldn't) (?:yet |been )*(?:fix(?:ed)?|solv(?:ed?|ing)|resolv(?:e|ed)|done|finished|cancelled|working|complete)\b|",
        r"(?:正在|还在|仍在|开始)(?:修复|解决|完成)?|进行中|卡在|卡住|坏了|蓝屏|死机|报错|崩溃|失败|故障|出问题|打不开|连不上|",
        r"\b(?:started|working on|still|stuck|broken|broke|crash(?:ed|ing|es)?|failed|blue[- ]?screen(?:ed|ing)?|bsod|in progress)\b)|",
        r"(?P<cancel>不打算|不准备|不想再|取消|放弃|搁置|作罢|中止|终止|不去了|不做了|\b(?:cancel(?:l?ed)?|called off|gave up|abandoned|no longer plan to)\b)|",
        r"(?P<done>弄好了?|搞定|搞好|解决了?|修好了?|修复了?|做好了|做完|完成了?|结束了|跑通了?|恢复正常|正常了|恢复了|成功了|通过了|搞完|装好了|搞掂|^好了$|",
        r"\b(?:fixed|solved|resolved|done|completed|finished|succeeded|passed|working again|got it working|back to normal|sorted (?:it )?out)\b)|",
        r"(?P<plan>打算|准备|计划|将要|想要|我想|我要|目标是|明天|下周|下个月|明年|改天|期待|",
        r"\b(?:planning to|plan to|going to|want to|hope to|my goal is|will|tomorrow|next (?:week|month|year))\b)"
    ));
    let mut state = None;
    for c in transitions.captures_iter(s) {
        let m = c.get(0).unwrap();
        let before = &s[..m.start()];
        if &c[0] == "我想" && s[m.end()..].starts_with(['哭', '起', '念', '你']) {
            continue;
        }
        let next = if c.name("cancel").is_some() {
            "cancelled"
        } else if c.name("done").is_some() {
            "resolved"
        } else if c.name("plan").is_some() {
            "planned"
        } else {
            "ongoing"
        };
        // “计划解决蓝屏” / “fixed the crash” name a symptom, not a relapse.
        if state.is_some_and(|old| matches!(old, "planned" | "cancelled" | "resolved"))
            && re!(r"^(?:蓝屏|死机|报错|故障|崩溃|失败|blue screen|bsod|crash|broken)$")
                .is_match(&c[0])
            && !re!(r"(?:又|再次|重新|还是|still )$").is_match(before)
        {
            continue;
        }
        if state == Some("planned") && next == "resolved" && !c[0].ends_with('了') {
            continue;
        }
        if state == Some("cancelled")
            && next == "planned"
            && !before.contains([',', ';', '。', '!'])
        {
            continue;
        }
        state = Some(next);
    }
    state
}

fn topic(s: &str) -> String {
    let reduced = re!(concat!(
        r"(?:今天|昨天|刚才|刚刚|昨晚|今晚|早上|最近|现在|目前|明天|下周|这次|上次|前几天|终于|已经|还是|再次|又一次|重新|结果|后来|好像|似乎|可能|",
        r"那个东西|这个东西|那件事|这件事|那个|这个|它|我的|我们|我把|我要|我想|我|还在|正在|打算|准备|计划|目标是|想要|把|又|",
        r"还没(?:有)?|尚未|取消了?|放弃了?|弄好了?|搞定了?|修好了?|修复了?|解决了?|完成了?|恢复正常了?|正常了|做好了|做完了?|结束了|成功了|搞好了|卡在|卡住了?)|",
        r"\b(?:i'm|i've|i|we|my|our|this|that|it|its|thing|again|earlier|today|yesterday|tomorrow|finally|already|just|still|now|",
        r"is|am|was|the|a|an|have|has|been|to|will|plan|planning|going|want|working on|stuck on|cancel(?:l?ed)?|fixed|solved|resolved|finished|done|completed|back to normal|got it working|sorted it out)\b"
    )).replace_all(s, " ");
    let reduced = trim(&reduced).trim_end_matches(['了', '呀', '啊', '啦', '吧', '呢']);
    reduced.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn terms(s: &str) -> HashSet<String> {
    let mut s = topic(&normalized_content(s));
    for (alias, canonical) in [
        (
            re!(concat!(
                r"(?:你还记得|还记得|还记不记得|之前|说过的?|提到的?|刚说的|怎么办|怎么样|怎么了|然后呢|后来呢|进展如何|有进展吗|",
                r"那件事情|这件事情|这事|那事|它们|咋样|啥情况|了吗|了没|没有|\b(?:what happened|how about|do you remember|remember|what about|any updates?|how did go|then)\b)"
            )),
            " ",
        ),
        // Preserve punctuation-bearing language names before tokenization.
        (re!(r"(?-u:\b)c\+\+"), "cpp"),
        (re!(r"(?-u:\b)c#"), "csharp"),
        (re!(r"\b(?:blue[- ]?screens?(?:ed|ing)?|bsod)\b"), "蓝屏"),
        (
            re!(r"笔记本电脑|电脑主机|\b(?:pc|computer|laptop)\b"),
            "电脑",
        ),
        (re!(r"\b(?:mobile phone|phone)\b"), "手机"),
        (re!(r"\bservers?\b"), "服务器"),
        (re!(r"\bdeploy(?:ed|ing|ment|ments)?\b"), "部署"),
        (re!(r"当机|宕机|闪退|\bcrash(?:es|ed|ing)?\b"), "崩溃"),
        (re!(r"\bcoffee\b"), "咖啡"),
        (
            re!(
                r"(?:的问题|问题|的故障|坏了?|出错|不行|出毛病|不正常|好了|没了|不再喜欢|不喜欢|喜欢|偏好|讨厌|\b(?:broken|broke|working|stopped|issue|problem|error|with|on|and|of|in|for|not|like|hate|dislike|prefer|love|yet)\b)"
            ),
            " ",
        ),
    ] {
        if let std::borrow::Cow::Owned(updated) = alias.replace_all(&s, canonical) {
            s = updated;
        }
    }
    tokenize(&s, true)
        .into_iter()
        .filter(|t| {
            !matches!(
                t.as_str(),
                "的" | "了"
                    | "吗"
                    | "呢"
                    | "在"
                    | "没"
                    | "是"
                    | "还"
                    | "不"
                    | "就"
                    | "都"
                    | "也"
                    | "这"
                    | "那"
                    | "事"
                    | "东西"
                    | "事情"
                    | "有"
                    | "个"
            )
        })
        .collect()
}

pub(super) fn vague(text: &str) -> bool {
    terms(text).is_empty()
}

pub(super) fn implicit_result(text: &str) -> bool {
    re!(r"^(?:我|刚才|刚刚|后来|最后|终于)*(?:换了|改了|试了|调了|重启了|装了|更新了|按你说的|按照你的|照做|tried |changed |replaced |restarted )").is_match(&normalized_content(text))
}

// A matching subject does not establish that two failures share a cause.
pub(super) fn different_incidents(previous: &str, current: &str) -> bool {
    let fault = re!(
        r"失败|异常|故障|报错|蓝屏|死机|崩溃|打不开|连不上|坏了|\b(?:failure|failed|crashed|error|broken)\b"
    );
    let a = normalized_content(previous);
    let b = normalized_content(current);
    if !fault.is_match(&a) || !fault.is_match(&b) || a == b {
        return false;
    }
    let cause = re!(r"(?:原因是?|因为|由于|导致|because|due to|[,;:])\s*(.+)$");
    let period = re!(
        r"上个月|上周|前天|昨天|昨天晚上|今天|刚才|这次|上次|昨晚|\b(?:yesterday|today|last week|this time)\b"
    );
    matches!((cause.captures(&a),cause.captures(&b)),(Some(x),Some(y)) if x[1]!=y[1])
        || matches!((period.find(&a),period.find(&b)),(Some(x),Some(y)) if x.as_str()!=y.as_str())
}

pub(super) fn shared_milestone(text: &str) -> bool {
    re!(r"(?:我和你|我们|咱们|你帮我|我们俩|我俩|咱俩).{0,40}(?:认识|第一次|一起|解决|遇见|完成|修好|合作|见面|部署|迁移)|(?:给你|我叫你).{0,8}(?:取名|起名|名字|叫)|\b(?:we first met|we .{0,16}together|you helped me|we solved|i named you)\b").is_match(&normalized_content(text))
}

pub(super) fn similarity(a: &str, b: &str) -> f64 {
    overlap(&terms(a), &terms(b))
}

pub(super) fn overlap(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    let overlap = a.intersection(b).count();
    if overlap == 0 {
        return 0.0;
    }
    // Symmetric Dice with a containment bonus for short follow-ups (“蓝屏”).
    let dice = 2.0 * overlap as f64 / (a.len() + b.len()) as f64;
    if overlap == a.len().min(b.len()) {
        0.4 + 0.6 * dice
    } else if a.difference(b).any(|term| term.is_ascii())
        && b.difference(a).any(|term| term.is_ascii())
        && a.intersection(b).all(|term| !term.is_ascii())
    {
        // Do not let the identical Chinese scaffolding outweigh different
        // identifiers in “Orion 项目部署” and “Sirius 项目部署”.
        dice * 0.5
    } else {
        dice
    }
}

pub(super) fn extract(text: &str) -> Option<Signal> {
    let normalized = normalized_content(text).replace('’', "'");
    let s = trim(&normalized);
    if unasserted(s) {
        return None;
    }
    let correction = re!(concat!(
        r"更正|纠正|说错|记错|搞错|弄错|不对[, ]|其实不是|而是|不再|再也不|改成|改为|从今以后|",
        r"\b(?:correction|actually|i meant|i was wrong|no longer|anymore|changed my mind|instead)\b"
    ))
    .is_match(s);
    let s = re!(
        r"^(?:更正一下|更正|纠正一下|不对|我说错了|你记错了|其实|correction|actually|i meant)[:, ]*"
    )
    .replace(s, "");
    let s = s.as_ref();
    let recurrence = re!(r"又|再次|再度|复发|重现|第二次|\b(?:again|another time|recurred|returned|once more|second time)\b").is_match(s);
    let mut out = Signal {
        title: String::new(),
        kind: "episode",
        status: "ongoing",
        emotion: emotion(s),
        key: None,
        polarity: 0,
        correction,
        recurrence,
        temporary_choice: false,
    };
    let weak = hedged(s);
    let short_term = temporary(s);
    if !weak && !short_term {
        if preference(s, &mut out) {
            return Some(out);
        }
        let claim = s.rsplit([',', '。', ';', '!']).next().unwrap_or(s).trim();
        if fact(claim, &mut out) {
            return Some(out);
        }
    }
    if !weak && experience(s, &mut out) {
        return Some(out);
    }
    let state = status(s);
    let everyday = re!(concat!(
        r"换了|买了|去了|遇到|碰到|参加|收到|发生|吵架|生病|感冒|失眠|加班|搬家|面试|考试|出差|旅行|约会|上线|发布|部署|编译|安装|开发|调试|重启|学习|学会|报了|丢了|离职|入职|",
        r"^(?:我|今天|昨天|刚才|昨晚|这次|暂时|最近).+了$|",
        r"\b(?:went|bought|got|met|visited|lost|moved|joined|worked on|interview|exam|trip|meeting|deployed|installed|learned|launched|yesterday|today|tonight)\b"
    ));
    let choice =
        short_term && re!(r"喜欢|偏好|想喝|不喝|想吃|不吃|\b(?:like|prefer|want)\b").is_match(s);
    out.temporary_choice = choice;
    let shared = shared_milestone(s);
    if state.is_none() && out.emotion.is_none() && !everyday.is_match(s) && !choice && !shared {
        return None;
    }
    out.status = state.unwrap_or(if shared || choice || out.emotion.is_some() {
        "resolved"
    } else {
        "ongoing"
    });
    if out.status == "planned" {
        out.kind = "goal";
    }
    let title = topic(s);
    let title = if title.chars().any(char::is_alphanumeric) {
        &title
    } else {
        s
    };
    out.title = title.chars().take(96).collect();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(text: &str) -> Signal {
        extract(text).unwrap_or_else(|| panic!("Missing signal for {text}"))
    }

    #[test]
    fn a_relapse_has_a_subject_even_when_the_device_is_omitted() {
        let first = signal("电脑又蓝屏了");
        assert_eq!(first.status, "ongoing");
        let change = "换了内存条，好像正常了";
        assert_eq!(signal(change).status, "resolved");
        assert!(uncertain(change));
        assert!(signal(change).title.contains("内存条"));
        let relapse = signal("又蓝屏了");
        assert!(relapse.recurrence && !vague("又蓝屏了"));
        assert_eq!(relapse.title, "蓝屏");
        assert!(similarity(&first.title, &relapse.title) >= 0.5);
        let ambiguous = signal("那个东西又坏了");
        assert!(ambiguous.recurrence && vague("那个东西又坏了") && vague(&ambiguous.title));
    }

    #[test]
    fn bare_updates_need_context_but_topics_survive_status_changes() {
        let project = signal("手机服务器部署卡在向量模型");
        assert_eq!(project.status, "ongoing");
        assert!(project.title.contains("向量模型"));
        for update in [
            "我终于弄好了",
            "它解决了",
            "I finally fixed it!",
            "I got it working!",
        ] {
            let s = signal(update);
            assert_eq!(s.status, "resolved", "{update}");
            assert!(vague(update) && vague(&s.title), "{update}: {s:?}");
        }
        for update in [
            "向量模型还没解决",
            "我正在修复数据库",
            "我还没有修好电脑",
            "The server is not fixed yet",
            "修好了，但又坏了",
        ] {
            assert_eq!(signal(update).status, "ongoing", "{update}");
        }
        for plan in ["我计划明天解决蓝屏问题", "I plan to deploy tomorrow."] {
            let s = signal(plan);
            assert_eq!((s.kind, s.status), ("goal", "planned"));
        }
        for cancel in ["我取消了旅行", "I cancelled my trip", "我取消了明天的旅行"] {
            assert_eq!(signal(cancel).status, "cancelled");
        }
    }

    #[test]
    fn follow_up_questions_do_not_introduce_a_new_subject() {
        for question in [
            "那个怎么样了？",
            "还记得上次那件事吗",
            "然后呢？",
            "What happened to it?",
            "Any update on that?",
        ] {
            assert!(vague(question), "{question}");
            assert!(extract(question).is_none());
        }
        for specific in [
            "还记得蓝屏吗？",
            "手机怎么样了",
            "Any updates on the server?",
        ] {
            assert!(!vague(specific), "{specific}");
        }
    }

    #[test]
    fn preference_changes_share_an_object_and_exclude_temporary_choices() {
        for (positive, negative) in [
            ("我喜欢喝咖啡", "我现在不喝咖啡了"),
            ("我爱喝咖啡", "更正一下，我不喜欢咖啡"),
            ("平时我比较喜欢咖啡", "我以前喜欢喝咖啡，但现在不喜欢了"),
            ("I like drinking coffee.", "I don't like coffee anymore."),
            ("I like coffee", "我不再喝咖啡了"),
            ("我喜欢用Ｒｕｓｔ", "我不再喜欢用 Rust 了"),
            ("我喜欢用 Go", "我不再喜欢用 Go 了"),
        ] {
            let before = signal(positive);
            let after = signal(negative);
            assert_eq!((before.kind, before.polarity), ("preference", 1));
            assert_eq!((after.kind, after.polarity), ("preference", -1));
            assert!(
                before.key.is_some() && before.key == after.key && after.correction,
                "{before:?} / {after:?}"
            );
        }
        for temporary in [
            "我今天不喝咖啡",
            "这次我喜欢换成茶",
            "I prefer tea today.",
            "暂时不喜欢咖啡了",
        ] {
            let s = signal(temporary);
            assert!(s.key.is_none() && s.kind == "episode", "{temporary}");
        }
        let work = signal("工作时我喜欢使用 Rust");
        assert_ne!(work.key, signal("我喜欢 Rust").key);
        assert_ne!(work.key, signal("工作时我喜欢使用 Python").key);
        assert_eq!(work.key, signal("工作时，我更偏好 Rust").key);
        assert_ne!(
            signal("At work, I prefer Rust").key,
            signal("I prefer Rust").key
        );
        assert_ne!(
            signal("在 Atlas 项目里，我偏好 Rust").key,
            signal("在 Beta 项目中我偏好 Rust").key
        );
    }

    #[test]
    fn do_not_learn_sarcasm_questions_or_someone_elses_words() {
        for text in [
            "她说我喜欢咖啡",
            "我朋友喜欢咖啡",
            "我朋友在工作时喜欢喝咖啡",
            "我同事说，我喜欢喝咖啡",
            "我喜欢咖啡吗？",
            "我喜欢咖啡才怪",
            "我可太喜欢加班了",
            "“我喜欢咖啡”",
            "哈哈",
            "好的",
            "I love coffee /s",
            "Maybe I like tea",
            "John said I like coffee.",
            "我不讨厌咖啡",
            "我不是不喜欢咖啡",
        ] {
            assert!(extract(text).is_none_or(|s| s.key.is_none()), "{text}");
        }
        assert!(uncertain("我猜她应该换电脑了"));
        assert!(uncertain("He said I like coffee"));
        assert!(!uncertain("我不喜欢咖啡"));
    }

    #[test]
    fn durable_facts_and_practical_lessons_use_distinct_keys() {
        let address = signal("我住在杭州");
        assert_eq!(address.kind, "fact");
        assert_eq!(address.key, signal("更正，我现在住在上海").key);
        assert_ne!(address.key, signal("我叫小王").key);
        let practice = signal("生产部署应该自己编译");
        assert_eq!((practice.kind, practice.polarity), ("experience", 1));
        assert_eq!(practice.key, signal("生产部署不应该自己编译").key);
        let method = signal("我发现重启路由器有效");
        let failed = signal("重启路由器没用");
        assert_eq!(method.key, failed.key);
        assert_eq!((method.polarity, failed.polarity), (1, -1));
        assert_eq!(signal("我发现电脑又蓝屏了").kind, "episode");
        assert_eq!(signal("I worked on the project").kind, "episode");
    }

    #[test]
    fn emotion_can_change_and_can_be_negated() {
        assert_eq!(signal("今天面试好紧张").emotion, Some("anxiety"));
        assert_eq!(
            signal("一开始很紧张，后来松了一口气").emotion,
            Some("relief")
        );
        assert_eq!(
            signal("I passed the exam, I'm so happy!").emotion,
            Some("joy")
        );
        assert_eq!(signal("服务崩溃了").emotion, None);
        assert_eq!(signal("考试通过了，我不再紧张").emotion, None);
    }

    #[test]
    fn similarity_uses_meaningful_terms_and_is_symmetric() {
        for (a, b) in [
            ("PC blue screen", "电脑蓝屏"),
            ("我今天终于修好了向量模型", "向量模型问题"),
            ("server deployment", "部署服务器"),
            ("我喜欢咖啡", "咖啡"),
        ] {
            let sim = similarity(a, b);
            assert!((0.5..=1.0).contains(&sim), "{a} and {b}: {sim}");
            assert_eq!(sim, similarity(b, a));
        }
        for (a, b) in [
            ("我终于弄好了", "它又坏了"),
            ("电脑蓝屏", "手机蓝屏"),
            ("电脑故障", "冰箱故障"),
            ("Orion 项目部署", "Sirius 项目部署"),
            ("C++ 项目开发", "C# 项目开发"),
            ("", ""),
        ] {
            assert!(similarity(a, b) < 0.5, "{a} and {b}");
        }
    }
}
