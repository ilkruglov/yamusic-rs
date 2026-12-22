//! Общие форматтеры: склонения, разряды чисел, форматы времени и дат.

/// Названия месяцев в родительном падеже.
pub const MONTHS: [&str; 12] = [
    "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря",
];

/// Склонение слова по числу без самого числа.
pub fn plural_word<'a>(n: u64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    }
}

/// Число с разрядами и склонённым словом.
pub fn plural(n: u64, one: &str, few: &str, many: &str) -> String {
    format!("{} {}", group_digits(n), plural_word(n, one, few, many))
}

/// «6 441 232»: разряды через пунктуационный пробел U+2008.
pub fn group_digits(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::with_capacity(d.len() + d.len() / 3 * 3);
    for (i, ch) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push('\u{2008}');
        }
        out.push(ch);
    }
    out
}

/// Форматировать число треков со склонением.
pub fn tracks_word(n: u64) -> String {
    plural(n, "трек", "трека", "треков")
}

/// Форматировать число слушателей в месяц.
pub fn listeners_word(n: u64) -> String {
    format!("{} в месяц", plural(n, "слушатель", "слушателя", "слушателей"))
}

/// Форматировать секунды как `MM:SS`.
pub fn mmss(secs: f32) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// Форматировать миллисекунды как `MM:SS` с округлением.
pub fn mm_ss(ms: u64) -> String {
    let s = (ms + 500) / 1000;
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// Дата релиза по Москве: «13 октября 2026 г.».
pub fn release_date(iso: &str) -> String {
    let n = |r: std::ops::Range<usize>| iso.get(r).and_then(|s| s.parse::<u32>().ok());
    let (Some(mut y), Some(mut m), Some(mut d)) = (n(0..4), n(5..7), n(8..10)) else { return String::new() };
    if !(1..=12).contains(&m) {
        return String::new();
    }
    if n(11..13).unwrap_or(0) + 3 >= 24 {
        let days = match m {
            2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        d += 1;
        if d > days {
            d = 1;
            m += 1;
            if m > 12 {
                m = 1;
                y += 1;
            }
        }
    }
    format!("{d} {} {y} г.", MONTHS[m as usize - 1])
}

/// Дата без года в текущем году: «13 октября» или «13 октября 2025».
pub fn date_ru(iso: &str) -> String {
    let mut it = iso.get(..10).unwrap_or("").split('-').map(|p| p.parse::<u32>().unwrap_or(0));
    let (y, m, d) = (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0));
    if m == 0 || m > 12 {
        return String::new();
    }
    let this_year = 1970 + (crate::config::now_secs() / 31_556_952) as u32;
    if y == this_year {
        format!("{d} {}", MONTHS[m as usize - 1])
    } else {
        format!("{d} {} {y}", MONTHS[m as usize - 1])
    }
}

/// «Продолжительность»: `time.hours` и `time.minutes-left` через пробел, часы и минуты — с
/// округлением вниз (функция `J` модуля), каждая часть только если больше нуля.
pub fn hours_minutes(sec: u64) -> String {
    let (h, m) = (sec / 3600, sec / 60 % 60);
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h} {}", plural_word(h, "час", "часа", "часов")));
    }
    if m > 0 {
        parts.push(format!("{m} {}", plural_word(m, "минута", "минуты", "минут")));
    }
    parts.join(" ")
}

/// «4,5 часа», «4 часа», «45 минут» — как в «Любимых исполнителях».
pub fn listen_time(secs: u64) -> String {
    if secs < 3600 {
        let m = (secs + 30) / 60;
        return format!("{m} {}", plural_word(m, "минута", "минуты", "минут"));
    }
    let halves = (secs + 900) / 1800;
    let (h, half) = (halves / 2, halves % 2 == 1);
    if half {
        format!("{h},5 часа")
    } else {
        format!("{h} {}", plural_word(h, "час", "часа", "часов"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_and_minutes() {
        assert_eq!(hours_minutes(2 * 3600 + 5 * 60 + 59), "2 часа 5 минут");
        assert_eq!(hours_minutes(3600), "1 час");
        assert_eq!(hours_minutes(11 * 3600 + 21 * 60), "11 часов 21 минута");
        assert_eq!(hours_minutes(30), "");
    }

    #[test]
    fn listen_times() {
        assert_eq!(listen_time(2700), "45 минут");
        assert_eq!(listen_time(4 * 3600), "4 часа");
        assert_eq!(listen_time(4 * 3600 + 1800), "4,5 часа");
        assert_eq!(listen_time(5 * 3600 + 100), "5 часов");
    }

    #[test]
    fn words() {
        assert_eq!(tracks_word(1), "1 трек");
        assert_eq!(tracks_word(3), "3 трека");
        assert_eq!(tracks_word(11), "11 треков");
        assert_eq!(listeners_word(1964082), "1\u{2008}964\u{2008}082 слушателя в месяц");
    }

    #[test]
    fn durations() {
        assert_eq!(mm_ss(0), "00:00");
        assert_eq!(mm_ss(65_400), "01:05");
        assert_eq!(mm_ss(65_600), "01:06");
        assert_eq!(mmss(125.9), "02:05");
        assert_eq!(mmss(-3.0), "00:00");
    }
}
