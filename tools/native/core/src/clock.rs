use super::*;

pub(super) fn listing(seconds: u64, now: Option<u64>) -> Result<(String, &'static str)> {
    let recent = now.is_some_and(|t| {
        seconds <= t.saturating_add(3600) && t.saturating_sub(seconds) < 183 * 86_400
    });
    let format = if recent { "+%b %e %H:%M" } else { "+%b %e  %Y" };
    let mut text = date(seconds, &[format.into()])?;
    text.pop();
    Ok((text, &format[1..]))
}

pub(super) fn date(seconds: u64, args: &[String]) -> Result<String> {
    let mut fmt = None;
    for x in args {
        match x.as_str() {
            "-u" | "--utc" | "--universal" => {}
            s if s.starts_with('+') && fmt.is_none() => fmt = Some(&s[1..]),
            _ => return Err("date: unsupported argument".into()),
        }
    }
    let days = seconds / 86400;
    if days > 2_932_896 {
        return Err("date out of range".into());
    }
    let weekday = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][((days + 4) % 7) as usize];
    let mut year = 1970;
    let mut rem = days;
    let leap = |y: u64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    loop {
        let len = 365 + u64::from(leap(year));
        if rem < len {
            break;
        }
        rem -= len;
        year += 1;
    }
    let lengths = [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut i = 0;
    while rem >= lengths[i] {
        rem -= lengths[i];
        i += 1
    }
    let day = rem + 1;
    let month = i + 1;
    let name = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][i];
    let (h, m, s) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
    let mut out = String::new();
    let mut chars = fmt.unwrap_or("%a %b %e %T UTC %Y").chars();
    while let Some(c) = chars.next() {
        if out.len() > MAX_BYTES {
            return Err("date output limit".into());
        }
        if c != '%' {
            out.push(c);
            continue;
        }
        let val = match chars.next() {
            Some('s') => seconds.to_string(),
            Some('a') => weekday.into(),
            Some('b') => name.into(),
            Some('Y') => year.to_string(),
            Some('m') => format!("{month:02}"),
            Some('d') => format!("{day:02}"),
            Some('e') => format!("{day:2}"),
            Some('F') => format!("{year}-{month:02}-{day:02}"),
            Some('H') => format!("{h:02}"),
            Some('M') => format!("{m:02}"),
            Some('S') => format!("{s:02}"),
            Some('T') => format!("{h:02}:{m:02}:{s:02}"),
            Some('z') => "+0000".into(),
            Some('Z') => "UTC".into(),
            Some('%') => "%".into(),
            _ => return Err("date: unsupported format".into()),
        };
        out.push_str(&val);
    }
    out.push('\n');
    Ok(out)
}
#[test]
fn display_window_edges() {
    let stamp = 951782467; // 2000-02-29 00:01 UTC
    for (now, expected) in [
        (None, "Feb 29  2000"),
        (Some(stamp - 3601), "Feb 29  2000"),
        (Some(stamp - 3600), "Feb 29 00:01"),
        (Some(stamp + 183 * 86400 - 1), "Feb 29 00:01"),
        (Some(stamp + 183 * 86400), "Feb 29  2000"),
    ] {
        assert_eq!(listing(stamp, now).unwrap().0, expected);
    }
}

#[test]
fn leap_day_and_epoch() {
    assert_eq!(date(0, &[]).unwrap(), "Thu Jan  1 00:00:00 UTC 1970\n");
    assert_eq!(date(951782400, &["+%F".into()]).unwrap(), "2000-02-29\n");
    assert_eq!(listing(0, Some(951782400)).unwrap().0, "Jan  1  1970");
    assert_eq!(
        listing(951782467, Some(951782500)).unwrap().0,
        "Feb 29 00:01"
    );
}
