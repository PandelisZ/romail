//! Display formatting shared by the panes (dates, sizes, participants).
//! Pure functions; safe to call from `render`.

use chrono::{DateTime, Datelike, Local, TimeZone};
use rumomail_core::{Address, Timestamp};

fn local(ts: Timestamp) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(ts.as_millis()).single()
}

/// Compact date for list rows, relative to `now`: `14:05` today, `Mon` within
/// the last week, `12 Mar` this year, `12/03/24` before that.
pub fn list_date(ts: Timestamp, now: Timestamp) -> String {
    let (Some(date), Some(now)) = (local(ts), local(now)) else {
        return String::new();
    };
    let days = now
        .date_naive()
        .signed_duration_since(date.date_naive())
        .num_days();
    if days <= 0 {
        date.format("%H:%M").to_string()
    } else if days < 7 {
        date.format("%a").to_string()
    } else if date.year() == now.year() {
        date.format("%-d %b").to_string()
    } else {
        date.format("%d/%m/%y").to_string()
    }
}

/// Full date for the reader: `Mon 12 Mar 2026, 14:05`.
pub fn full_date(ts: Timestamp) -> String {
    local(ts).map_or_else(String::new, |date| {
        date.format("%a %-d %b %Y, %H:%M").to_string()
    })
}

/// `1.2 MB`, `340 KB`, `12 B`.
pub fn file_size(bytes: u64) -> String {
    const KB: f64 = 1024.;
    let b = bytes as f64;
    if b >= KB * KB * KB {
        format!("{:.1} GB", b / (KB * KB * KB))
    } else if b >= KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Sender column of a list row: `Maya`, `Maya, Jonas`, `Maya .. Priya (5)`.
/// `me` is every address of the user (accounts and aliases), shown as "me".
pub fn participants(
    people: &[Address],
    message_count: u32,
    me: Option<&rumomail_core::identity::Me>,
) -> String {
    let name = |a: &Address| -> String {
        if me.is_some_and(|me| me.is_me(&a.email)) {
            "me".to_owned()
        } else {
            a.short().to_owned()
        }
    };
    let mut out = match people {
        [] => "(no sender)".to_owned(),
        [one] => {
            if me.is_some_and(|me| me.is_me(&one.email)) {
                "me".to_owned()
            } else {
                one.display().to_owned()
            }
        }
        [a, b] => format!("{}, {}", name(a), name(b)),
        [first, .., last] => format!("{} .. {}", name(first), name(last)),
    };
    if message_count > 1 {
        out.push_str(&format!(" ({message_count})"));
    }
    out
}

/// `1 conversation`, `2,340 conversations`.
pub fn count_noun(count: u64, singular: &str, plural: &str) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (ix, ch) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{grouped} {}", if count == 1 { singular } else { plural })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::identity::Me;
    use std::time::Duration;

    #[test]
    fn list_dates_get_coarser_with_age() {
        // Noon local time today, so "a few hours ago" is still today.
        let noon = Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .and_then(|naive| Local.from_local_datetime(&naive).single())
            .expect("noon exists");
        let now = Timestamp::from_millis(noon.timestamp_millis());
        let hour = Duration::from_secs(3600);
        let today = list_date(now.minus(hour * 2), now);
        assert_eq!(today, "10:00");
        let weekday = list_date(now.minus(hour * 24 * 3), now);
        assert_eq!(weekday.len(), 3, "{weekday}");
        assert!(weekday.chars().all(char::is_alphabetic));
        let old = list_date(now.minus(hour * 24 * 800), now);
        assert_eq!(old.matches('/').count(), 2, "{old}");
        assert!(!full_date(now).is_empty());
    }

    #[test]
    fn sizes_and_counts() {
        assert_eq!(file_size(12), "12 B");
        assert_eq!(file_size(340 * 1024), "340 KB");
        assert_eq!(file_size(1_258_291), "1.2 MB");
        assert_eq!(file_size(3 * 1024 * 1024 * 1024), "3.0 GB");
        assert_eq!(
            count_noun(1, "conversation", "conversations"),
            "1 conversation"
        );
        assert_eq!(count_noun(0, "thread", "threads"), "0 threads");
        assert_eq!(
            count_noun(1_234_567, "thread", "threads"),
            "1,234,567 threads"
        );
    }

    #[test]
    fn participant_summaries() {
        let maya = Address::new("Maya Okafor", "maya@example.com");
        let jonas = Address::new("Jonas Weber", "jonas@example.com");
        let me = Address::new("Ada Lovelace", "ada@example.com");
        let bare = Address::bare("noreply@example.com");
        assert_eq!(participants(&[], 0, None), "(no sender)");
        assert_eq!(
            participants(std::slice::from_ref(&maya), 1, None),
            "Maya Okafor"
        );
        assert_eq!(participants(&[bare], 1, None), "noreply@example.com");
        assert_eq!(
            participants(
                &[maya.clone(), me.clone()],
                2,
                Some(&Me::single("ADA@example.com"))
            ),
            "Maya, me (2)"
        );
        assert_eq!(
            participants(
                &[maya, me.clone(), jonas],
                5,
                Some(&Me::single("ada@example.com"))
            ),
            "Maya .. Jonas (5)"
        );
        assert_eq!(
            participants(&[me], 1, Some(&Me::single("ada@example.com"))),
            "me"
        );
        // An alias is me too.
        let aliases = Me::from_emails([
            ("ada@example.com", rumomail_core::AccountId(1)),
            ("sales@example.com", rumomail_core::AccountId(1)),
        ]);
        assert_eq!(
            participants(
                &[Address::new("Sales", "Sales@example.com")],
                1,
                Some(&aliases)
            ),
            "me"
        );
    }
}
