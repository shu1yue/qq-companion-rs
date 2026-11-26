use chrono::FixedOffset;
use std::sync::{Mutex, MutexGuard};

/// 按 Unicode 字符数截断字符串（不追加省略号）。
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// 按 Unicode 字符数截断字符串；超出上限时末尾追加省略号 `…`。
pub fn truncate_chars_with_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// 根据小时偏移构造 `FixedOffset`，非法值安全回退为东八区（UTC+8）。
pub fn local_fixed_offset(tz_offset_hours: i32) -> FixedOffset {
    FixedOffset::east_opt(tz_offset_hours * 3600)
        .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).unwrap())
}

/// 抗毒化互斥锁获取：即便偶发持锁线程 panic，仍安全恢复内部数据而不导致全局级联雪崩。
pub fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
