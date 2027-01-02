use crate::models::Scene;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedDuration {
    Indefinite,
    Seconds(i64),
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerSleepCommand {
    DeepSleep {
        target_group_id: Option<String>,
        duration_secs: Option<i64>,
    },
    InvalidSleepDuration {
        raw: String,
    },
    InvalidCommandArg {
        cmd: String,
        raw: String,
    },
    Wake {
        target_group_id: Option<String>,
    },
    Status {
        target_group_id: Option<String>,
    },
    Stats {
        target_group_id: Option<String>,
    },
    Graph {
        target_group_id: Option<String>,
    },
    DeepDistill {
        target_group_id: Option<String>,
    },
}

pub fn parse_owner_sleep_command(
    raw_text: &str,
    scene: Scene,
    addressed_bot_in_group: bool,
    bot_aliases: &[String],
) -> Option<OwnerSleepCommand> {
    let mut text = raw_text.trim();
    if text.is_empty() {
        return None;
    }

    for alias in bot_aliases {
        let a = alias.trim();
        if a.is_empty() {
            continue;
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(text, a) {
            let trimmed = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ',' | '，' | ':' | '：' | '、')
            });
            if !trimmed.is_empty() {
                text = trimmed;
                break;
            }
        }
    }

    let is_slash = text.starts_with('/') || text.starts_with('／');
    if scene == Scene::Group && !addressed_bot_in_group && !is_slash {
        return None;
    }

    if is_slash {
        return parse_slash_command(text);
    }
    parse_natural_command(text, scene)
}

fn parse_slash_command(raw: &str) -> Option<OwnerSleepCommand> {
    let body = raw
        .trim_start_matches('/')
        .trim_start_matches('／')
        .trim();
    if body.is_empty() {
        return None;
    }
    let mut parts = body.split_whitespace();
    let cmd = parts.next()?.to_ascii_lowercase();
    let rest_tokens: Vec<&str> = parts.collect();
    let (target_group_id, remaining) = split_optional_group_id(&rest_tokens);

    match cmd.as_str() {
        "sleep" | "deepsleep" | "deep_sleep" | "深睡" | "休眠" | "暂停" | "闭嘴" => {
            if remaining.is_empty() {
                return Some(OwnerSleepCommand::DeepSleep {
                    target_group_id,
                    duration_secs: None,
                });
            }
            match parse_duration_strict(&remaining) {
                ParsedDuration::Indefinite => Some(OwnerSleepCommand::DeepSleep {
                    target_group_id,
                    duration_secs: None,
                }),
                ParsedDuration::Seconds(secs) => Some(OwnerSleepCommand::DeepSleep {
                    target_group_id,
                    duration_secs: Some(secs),
                }),
                ParsedDuration::Invalid => Some(OwnerSleepCommand::InvalidSleepDuration {
                    raw: remaining,
                }),
            }
        }
        "wake" | "wakeup" | "唤醒" | "起床" | "醒醒" | "恢复" => {
            if !remaining.is_empty() {
                return Some(OwnerSleepCommand::InvalidCommandArg {
                    cmd: "/wake".to_string(),
                    raw: remaining,
                });
            }
            Some(OwnerSleepCommand::Wake { target_group_id })
        }
        "status" | "stamina" | "体力" | "休眠状态" | "睡眠状态" => {
            if !remaining.is_empty() {
                return Some(OwnerSleepCommand::InvalidCommandArg {
                    cmd: "/status".to_string(),
                    raw: remaining,
                });
            }
            Some(OwnerSleepCommand::Status { target_group_id })
        }
        "stats" | "bill" | "cost" | "账单" | "统计" | "用量" => {
            if !remaining.is_empty() {
                return Some(OwnerSleepCommand::InvalidCommandArg {
                    cmd: "/stats".to_string(),
                    raw: remaining,
                });
            }
            Some(OwnerSleepCommand::Stats { target_group_id })
        }
        "graph" | "relations" | "图谱" | "关系图谱" => {
            if !remaining.is_empty() {
                return Some(OwnerSleepCommand::InvalidCommandArg {
                    cmd: "/graph".to_string(),
                    raw: remaining,
                });
            }
            Some(OwnerSleepCommand::Graph { target_group_id })
        }
        "deep_distill" | "deep_audit" | "redistill" | "重炼记忆" | "深度提炼" => {
            if !remaining.is_empty() {
                return Some(OwnerSleepCommand::InvalidCommandArg {
                    cmd: "/deep_distill".to_string(),
                    raw: remaining,
                });
            }
            Some(OwnerSleepCommand::DeepDistill { target_group_id })
        }
        _ => None,
    }
}

fn parse_natural_command(text: &str, scene: Scene) -> Option<OwnerSleepCommand> {
    if text.chars().count() > 24 || text.contains('?') || text.contains('？') {
        return None;
    }
    const DISCUSSION_WORDS: [&str; 14] = [
        "觉得", "合适", "还是", "方案", "机制", "怎么", "为什么", "为啥", "好不好", "行不行",
        "要不要", "是不是", "能不能", "讨论",
    ];
    if DISCUSSION_WORDS.iter().any(|w| text.contains(w)) {
        return None;
    }

    let clean = text.trim().trim_end_matches(|c: char| {
        matches!(
            c,
            '。' | '!' | '！' | '~' | '～' | '吧' | '呀' | '啊' | '啦' | '咯' | '哦' | '哈'
        )
    });

    if matches!(clean, "查体力" | "看体力" | "体力状态" | "休眠状态" | "睡眠状态") {
        return Some(OwnerSleepCommand::Status {
            target_group_id: None,
        });
    }
    if matches!(clean, "查账单" | "看账单" | "今日用量" | "今天花了多少" | "用量统计") {
        return Some(OwnerSleepCommand::Stats {
            target_group_id: None,
        });
    }
    if matches!(clean, "查图谱" | "看图谱" | "关系图谱" | "社交图谱") {
        return Some(OwnerSleepCommand::Graph {
            target_group_id: None,
        });
    }

    const WAKE_EXACT: [&str; 18] = [
        "醒醒", "快醒醒", "醒来", "醒吧", "该醒了", "起床", "起床了", "起来", "快起来", "开工",
        "上线", "恢复", "取消深睡", "解除深睡", "别睡了", "别赖床", "出来干活", "回来",
    ];
    let wake_trimmed = clean
        .trim_start_matches("全群")
        .trim_start_matches("群里")
        .trim();
    let wake_clauses: Vec<&str> = wake_trimmed
        .split(['，', ',', '、', ' ', '！', '!'])
        .map(|part| {
            part.trim().trim_end_matches(|c: char| {
                matches!(c, '。' | '~' | '～' | '吧' | '呀' | '啊' | '啦' | '咯' | '哦' | '哈')
            })
        })
        .filter(|part| !part.is_empty())
        .collect();
    if !wake_clauses.is_empty()
        && wake_clauses.len() <= 3
        && wake_clauses.iter().all(|c| WAKE_EXACT.contains(c))
    {
        return Some(OwnerSleepCommand::Wake {
            target_group_id: None,
        });
    }

    let without_owner_call_tail = clean
        .replace("直到我叫你", "")
        .replace("等我叫你", "")
        .replace("等我喊你", "")
        .replace("直到我喊你", "");
    if without_owner_call_tail.contains('我') || clean.contains("晚安") {
        return None;
    }

    let sleep_prefixes: &[&str] = match scene {
        Scene::Group => &[
            "进入深睡", "去深睡", "开启深睡", "先深睡", "深睡", "进入休眠", "去休眠", "先休眠",
            "休眠", "去睡觉", "睡觉去", "先睡一会儿", "先睡一会", "先睡会儿", "先睡会", "先去睡",
            "睡一会儿", "睡一会", "睡会儿", "睡会", "休息一会儿", "休息一会", "休息会儿", "休息一下",
            "先休息", "歇一会儿", "歇一会", "歇会儿", "先歇会儿", "先闭嘴", "闭嘴", "先静音",
            "静音", "先暂停", "暂停一下", "暂停", "下线休息",
        ],
        Scene::Private => &[
            "全群深睡", "群里深睡", "进入深睡", "去深睡", "开启深睡", "深睡", "全群休眠",
            "进入休眠", "全群暂停", "群里暂停", "全群静音", "群里静音", "全群闭嘴", "群里闭嘴",
        ],
    };

    for &prefix in sleep_prefixes {
        if let Some(rest) = clean.strip_prefix(prefix) {
            let tail = rest.trim();
            if tail.is_empty()
                || matches!(
                    tail,
                    "一直"
                        | "永久"
                        | "直到我叫你"
                        | "等我叫你"
                        | "等我喊你"
                        | "直到我喊你"
                        | "一会"
                        | "一会儿"
                        | "会儿"
                        | "会"
                        | "吧"
                        | "先"
                )
            {
                let default_dur = if matches!(tail, "一会" | "一会儿" | "会儿" | "会")
                    || matches!(
                        prefix,
                        "先睡一会儿"
                            | "先睡一会"
                            | "先睡会儿"
                            | "先睡会"
                            | "睡一会儿"
                            | "睡一会"
                            | "睡会儿"
                            | "睡会"
                            | "休息一会儿"
                            | "休息一会"
                            | "休息会儿"
                            | "休息一下"
                            | "先休息"
                            | "歇一会儿"
                            | "歇一会"
                            | "歇会儿"
                            | "先歇会儿"
                            | "暂停一下"
                            | "先闭嘴"
                            | "闭嘴"
                            | "先暂停"
                            | "暂停"
                    )
                {
                    Some(3600)
                } else {
                    None
                };
                return Some(OwnerSleepCommand::DeepSleep {
                    target_group_id: None,
                    duration_secs: default_dur,
                });
            }
            if let ParsedDuration::Seconds(dur) = parse_duration_strict(tail) {
                return Some(OwnerSleepCommand::DeepSleep {
                    target_group_id: None,
                    duration_secs: Some(dur),
                });
            }
        }
    }
    None
}

fn split_optional_group_id(tokens: &[&str]) -> (Option<String>, String) {
    if let Some(first) = tokens.first() {
        if first.len() >= 5 && first.len() <= 15 && first.bytes().all(|b| b.is_ascii_digit()) {
            return (Some((*first).to_string()), tokens[1..].join(" "));
        }
    }
    (None, tokens.join(" "))
}

/// 严格时长解析：区分“明确永久 / 合法时长（含 `1个半小时`、`两个半小时`）/ 非法拼写（如 `30s` `abc`）”。
pub fn parse_duration_strict(raw: &str) -> ParsedDuration {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty()
        || matches!(
            t.as_str(),
            "forever" | "always" | "inf" | "永久" | "一直" | "直到我叫你" | "等我叫你" | "无限"
        )
    {
        return ParsedDuration::Indefinite;
    }

    if let Some((num, rest)) = extract_leading_number_and_unit(&t) {
        let rest_clean = rest.trim().trim_start_matches('个');
        if matches!(rest_clean, "半小时" | "半钟头" | "小时半" | "钟头半")
            && num.is_finite()
            && num > 0.0
        {
            let secs = (num * 3600.0 + 1800.0).round() as i64;
            return ParsedDuration::Seconds(secs.clamp(60, 365 * 86_400));
        }
    }

    if matches!(t.as_str(), "半小时" | "半个小时" | "半钟头") {
        return ParsedDuration::Seconds(1800);
    }
    if t == "一刻钟" {
        return ParsedDuration::Seconds(900);
    }
    if t == "半天" {
        return ParsedDuration::Seconds(12 * 3600);
    }
    if matches!(t.as_str(), "今晚" | "今天") {
        return ParsedDuration::Seconds(8 * 3600);
    }

    let cleaned = t
        .replace("个小时", "h")
        .replace("小时", "h")
        .replace("钟头", "h")
        .replace("hrs", "h")
        .replace("hr", "h")
        .replace("分钟", "m")
        .replace("mins", "m")
        .replace("min", "m")
        .replace("分", "m")
        .replace("天", "d")
        .replace("days", "d")
        .replace("day", "d");

    let Some((num_val, unit_part)) = extract_leading_number_and_unit(&cleaned) else {
        return ParsedDuration::Invalid;
    };
    if !num_val.is_finite() || num_val <= 0.0 {
        return ParsedDuration::Invalid;
    }
    let unit = unit_part.trim();
    let mult = match unit {
        "m" | "" => 60.0,
        "h" => 3600.0,
        "d" => 86_400.0,
        _ => return ParsedDuration::Invalid,
    };
    let secs = (num_val * mult).round() as i64;
    ParsedDuration::Seconds(secs.clamp(60, 365 * 86_400))
}

pub fn parse_duration_secs(raw: &str) -> Option<i64> {
    match parse_duration_strict(raw) {
        ParsedDuration::Seconds(s) => Some(s),
        _ => None,
    }
}

fn extract_leading_number_and_unit(s: &str) -> Option<(f64, &str)> {
    let trimmed = s.trim();
    let digit_end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    if digit_end > 0 {
        let num = trimmed[..digit_end].parse::<f64>().ok()?;
        return Some((num, &trimmed[digit_end..]));
    }

    const CN_NUMS: [(&str, f64); 15] = [
        ("三十", 30.0),
        ("二十", 20.0),
        ("十五", 15.0),
        ("十二", 12.0),
        ("十", 10.0),
        ("九", 9.0),
        ("八", 8.0),
        ("七", 7.0),
        ("六", 6.0),
        ("五", 5.0),
        ("四", 4.0),
        ("三", 3.0),
        ("两", 2.0),
        ("二", 2.0),
        ("一", 1.0),
    ];
    for (word, val) in CN_NUMS {
        if let Some(rest) = trimmed.strip_prefix(word) {
            return Some((val, rest));
        }
    }
    None
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() || !s.is_char_boundary(prefix.len()) {
        return None;
    }
    if s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// 识别普通群友对机器人明确表达的驱赶/闭嘴短句（用于触发局部 20 分钟个人冷静退避，绝不越权关停全群）。
pub fn is_non_owner_dismissal(raw_text: &str) -> bool {
    let text = raw_text.trim();
    if text.is_empty()
        || text.chars().count() > 36
        || text.contains('?')
        || text.contains('？')
    {
        return false;
    }
    const DISCUSSION_EXCLUDES: [&str; 11] = [
        "怎么", "为什么", "为啥", "是不是", "能不能", "觉得", "测试", "别吵架", "别吵了", "哈哈", "笑死",
    ];
    if DISCUSSION_EXCLUDES.iter().any(|w| text.contains(w)) {
        return false;
    }
    const DISMISSAL_CUES: [&str; 17] = [
        "闭嘴", "闭上嘴", "封住嘴", "嘴巴封住", "嘴封住", "封嘴", "一边玩去", "一边待着",
        "一边凉快", "别吵", "少插嘴", "别插嘴", "别烦我", "别烦", "消停", "滚一边", "别说话",
    ];
    if DISMISSAL_CUES.iter().any(|c| text.contains(c)) {
        return true;
    }
    text.contains('嘴') && (text.contains("封住") || text.contains("堵住"))
}

pub fn format_duration_cn(secs: i64) -> String {
    let s = secs.max(60);
    if s >= 86_400 {
        let days = s / 86_400;
        let rem_h = (s % 86_400) / 3600;
        if rem_h > 0 {
            format!("{days}天{rem_h}小时")
        } else {
            format!("{days}天")
        }
    } else if s >= 3600 {
        let h = s / 3600;
        let rem_m = (s % 3600) / 60;
        if rem_m > 0 {
            format!("{h}小时{rem_m}分钟")
        } else {
            format!("{h}小时")
        }
    } else {
        let m = (s + 59) / 60;
        format!("{m}分钟")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aliases() -> Vec<String> {
        vec!["小星".to_string(), "星澜".to_string(), "星姐".to_string()]
    }

    #[test]
    fn owner_sleep_and_stats_commands_parse_cleanly() {
        assert_eq!(
            parse_owner_sleep_command("深睡", Scene::Group, true, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: None,
                duration_secs: None,
            })
        );
        assert_eq!(
            parse_owner_sleep_command("先闭嘴半小时", Scene::Group, true, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: None,
                duration_secs: Some(1800),
            })
        );
        assert_eq!(
            parse_owner_sleep_command("/sleep 1个半小时", Scene::Group, false, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: None,
                duration_secs: Some(5400),
            })
        );
        assert_eq!(
            parse_owner_sleep_command("/sleep 两个半小时", Scene::Group, false, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: None,
                duration_secs: Some(9000),
            })
        );
        assert_eq!(
            parse_owner_sleep_command("/sleep 30s", Scene::Group, false, &aliases()),
            Some(OwnerSleepCommand::InvalidSleepDuration {
                raw: "30s".to_string(),
            })
        );
        assert_eq!(
            parse_owner_sleep_command("/sleep forever", Scene::Group, false, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: None,
                duration_secs: None,
            })
        );
        assert_eq!(
            parse_owner_sleep_command("/stats", Scene::Private, false, &aliases()),
            Some(OwnerSleepCommand::Stats {
                target_group_id: None,
            })
        );
        assert_eq!(
            parse_owner_sleep_command("我去睡觉了", Scene::Private, false, &aliases()),
            None
        );
        // “先睡会儿” / “暂停一下” 应默认 1 小时（3600s）而非 365 天
        assert_eq!(
            parse_owner_sleep_command("先睡会儿", Scene::Group, true, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: None,
                duration_secs: Some(3600),
            })
        );
        assert_eq!(
            parse_owner_sleep_command("/sleep 12345 1h", Scene::Private, false, &aliases()),
            Some(OwnerSleepCommand::DeepSleep {
                target_group_id: Some("12345".to_string()),
                duration_secs: Some(3600),
            })
        );
        // 支持带逗号后缀的自然唤醒，同时不误劫持带业务问题的句子
        assert_eq!(
            parse_owner_sleep_command("小星醒醒，别睡了", Scene::Group, true, &aliases()),
            Some(OwnerSleepCommand::Wake {
                target_group_id: None,
            })
        );
        assert_eq!(
            parse_owner_sleep_command("醒醒，帮我查下英伟达股价", Scene::Group, true, &aliases()),
            None
        );
        // 口语“睡一会 / 休息一下 / 歇会儿”均应生效并默认深睡 1 小时
        for phrase in ["小星睡一会", "小星睡会儿", "小星休息一下", "小星歇会儿"] {
            assert_eq!(
                parse_owner_sleep_command(phrase, Scene::Group, true, &aliases()),
                Some(OwnerSleepCommand::DeepSleep {
                    target_group_id: None,
                    duration_secs: Some(3600),
                }),
                "口语深睡应生效: {phrase}"
            );
        }
        assert_eq!(
            parse_owner_sleep_command("/graph 70001", Scene::Private, false, &aliases()),
            Some(OwnerSleepCommand::Graph {
                target_group_id: Some("70001".to_string()),
            })
        );
        assert_eq!(
            parse_owner_sleep_command("看图谱", Scene::Private, false, &aliases()),
            Some(OwnerSleepCommand::Graph {
                target_group_id: None,
            })
        );
    }

    #[test]
    fn non_owner_dismissal_matches_shutup_and_avoids_false_positives() {
        assert!(is_non_owner_dismissal("小星帮我，把猫猫嘴巴封住1个小时"));
        assert!(is_non_owner_dismissal("我有别的电脑一边玩去"));
        assert!(is_non_owner_dismissal("闭嘴吧你"));
        assert!(is_non_owner_dismissal("少插嘴"));
        assert!(!is_non_owner_dismissal("你怎么闭嘴了？"));
        assert!(!is_non_owner_dismissal("哈哈大家别吵架"));
        assert!(!is_non_owner_dismissal("猫猫闭嘴哈哈"));
        assert!(!is_non_owner_dismissal("我觉得闭嘴机制可以稍微柔和一点"));
        assert!(!is_non_owner_dismissal("今天晚上吃什么火锅"));
    }
}
