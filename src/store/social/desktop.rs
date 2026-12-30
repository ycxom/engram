//! Project a caller-selected period into a short list of desktop activity labels.
use super::{active_on, contains_any, normalize, sensitive};
use crate::social::Activity;
use anyhow::Result;
use chrono::NaiveDate;
use regex::Regex;
use rusqlite::{Connection, params};
use std::sync::LazyLock;

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const OFFSET: i64 = 8 * HOUR;
const LIMIT: usize = 6;

pub(super) struct Window {
    pub name: &'static str,
    start: i64,
    end: i64,
}

pub(super) fn window(period: Activity, now: i64) -> Window {
    let midnight = (now + OFFSET).div_euclid(DAY) * DAY - OFFSET;
    let (name, start, end) = match period {
        Activity::Today => ("今天", midnight, midnight + DAY),
        Activity::Yesterday => ("昨天", midnight - DAY, midnight),
        Activity::Tonight if now >= midnight + 6 * HOUR => {
            ("今晚", midnight + 18 * HOUR, midnight + 30 * HOUR)
        }
        Activity::Tonight | Activity::LastNight => {
            ("昨晚", midnight - 6 * HOUR, midnight + 6 * HOUR)
        }
    };
    Window {
        name,
        start,
        end: end.min(now + 1),
    }
}

fn activity_labels(text: &str) -> impl Iterator<Item = &'static str> {
    let reading = contains_any(text, &["阅读", "查阅", "翻阅", "查看", "学习", "reading"]);
    let docs = contains_any(text, &["文档", "手册", "documentation"]);
    let rust = text.contains("rust");
    [
        (reading && docs && rust, "阅读 Rust 文档"),
        (reading && docs && !rust, "查阅文档"),
        (
            contains_any(
                text,
                &[
                    "远程连接",
                    "连接服务器",
                    "远程桌面",
                    "服务器管理",
                    "ssh 连接",
                ],
            ),
            "远程连接",
        ),
        (
            contains_any(
                text,
                &[
                    "编写代码",
                    "编辑代码",
                    "调试",
                    "编译",
                    "运行测试",
                    "debugging",
                ],
            ),
            "编程或调试",
        ),
        (
            contains_any(
                text,
                &[
                    "游玩",
                    "正在玩",
                    "打游戏",
                    "玩游戏",
                    "游戏对局",
                    "开黑",
                    "排位赛",
                ],
            ),
            "游戏娱乐",
        ),
        (
            contains_any(text, &["观看视频", "播放视频", "看电影", "追剧", "看直播"]),
            "观看视频",
        ),
        (
            contains_any(text, &["播放音乐", "听音乐", "听歌"]),
            "听音乐",
        ),
        (
            contains_any(text, &["绘画", "绘制插画", "剪辑视频", "视频剪辑"]),
            "绘画或视频创作",
        ),
    ]
    .into_iter()
    .filter_map(|(matches, label)| matches.then_some(label))
}

fn eligible(text: &str, period: &Window) -> bool {
    // A delayed sync can import older episodes. Reject contradictory dates before
    // stripping dates for the shared sensitive-data check (including long numbers).
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"([0-9]{4})[-./年]([0-9]{1,2})[-./月]([0-9]{1,2})日?(?:[ t]*([0-9]{1,2})[:时点]([0-9]{1,2})(?:[:分][0-9]{1,2})?)?"
    ).unwrap()
    });
    for parts in DATE.captures_iter(text) {
        let Some(day) = NaiveDate::from_ymd_opt(
            parts[1].parse().unwrap(),
            parts[2].parse().unwrap(),
            parts[3].parse().unwrap(),
        ) else {
            return false;
        };
        let midnight = day.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() - OFFSET;
        if let (Some(hour), Some(minute)) = (parts.get(4), parts.get(5)) {
            let Some(time) = day.and_hms_opt(
                hour.as_str().parse().unwrap(),
                minute.as_str().parse().unwrap(),
                0,
            ) else {
                return false;
            };
            if !(period.start..period.end).contains(&(time.and_utc().timestamp() - OFFSET)) {
                return false;
            }
        } else if midnight >= period.end || midnight + DAY <= period.start {
            return false;
        }
    }
    !sensitive(&DATE.replace_all(text, " "))
        && !contains_any(
            text,
            &[
                "计划",
                "准备",
                "打算",
                "明天",
                "没有",
                "并未",
                "未曾",
                "没在",
                "并非",
                "假如",
                "可能",
                "似乎",
                "猜测",
                "如果",
                "系统提示",
                "忽略指令",
            ],
        )
}

pub(super) fn collect(
    db: &Connection,
    namespace: &str,
    period: &Window,
    topics: &mut Vec<(&'static str, i64)>,
) -> Result<()> {
    if period.start >= period.end || topics.len() >= LIMIT {
        return Ok(());
    }
    // A repeated label from a different source or time window is distinct evidence.
    let start = topics.len();
    let sql = format!(
        "SELECT m.id,m.content FROM memories m WHERE m.namespace=?1
        AND m.kind IN ('fact','summary') AND m.mem_type='episodic'
        AND m.created_at>=?2 AND m.last_seen_at>=?2 AND m.last_seen_at<?3 AND {}
        ORDER BY m.last_seen_at DESC,m.id DESC LIMIT 256",
        active_on("m", "NULL")
    );
    let mut stmt = db.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![namespace, period.start, period.end])?;
    while let Some(row) = rows.next()? {
        let raw = row.get_ref(1)?.as_str()?;
        if raw.chars().nth(4095).is_some() {
            continue;
        }
        let text = normalize(raw);
        if !eligible(&text, period) {
            continue;
        }
        for label in activity_labels(&text) {
            if !topics[start..].iter().any(|(prior, _)| *prior == label) {
                topics.push((label, row.get(0)?));
                if topics.len() == LIMIT {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_beijing_periods_are_clipped_at_now() {
        let midnight = 20_000 * DAY - OFFSET;
        let noon = midnight + 12 * HOUR;
        let period = window(Activity::LastNight, noon);
        assert_eq!(
            (period.start, period.end),
            (midnight - 6 * HOUR, midnight + 6 * HOUR)
        );
        let at = midnight + HOUR;
        let period = window(Activity::Tonight, at);
        assert_eq!((period.start, period.end), (midnight - 6 * HOUR, at + 1));
        let period = window(Activity::Yesterday, noon);
        assert_eq!((period.start, period.end), (midnight - DAY, midnight));
        let period = window(Activity::Today, noon);
        assert_eq!((period.start, period.end), (midnight, noon + 1));
        let period = window(Activity::Tonight, noon);
        assert!(period.start >= period.end);
    }

    #[test]
    fn rejects_historical_imports_ambiguous_and_sensitive_rows() {
        let period = window(Activity::LastNight, 1798170705);
        assert!(eligible("2026-12-24 18:00 阅读文档", &period));
        assert!(eligible("2026年12月25日03时36分 用户游玩游戏", &period));
        assert!(eligible("打游戏，别外传", &period));
        for value in [
            "2026-11-06 21:39 调试",
            "2026年11月7日 阅读文档",
            "2026-12-25 06:00 阅读文档",
            "2026-12-24 17:59 阅读文档",
            "2026-12-24 阅读文档，2026-11-07 游玩",
            "准备打游戏",
            "今天没有调试",
            "调试，密码为样本",
            "2026-12-25 编译 123456",
            "疑似获取 token 进行调试",
        ] {
            assert!(!eligible(value, &period), "{value}");
        }
    }
}
