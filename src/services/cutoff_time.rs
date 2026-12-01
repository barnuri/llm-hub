use chrono::{DateTime, Local, LocalResult, NaiveTime, TimeZone, Utc};

/// Parses an RFC3339, host-local `HH:MM`, or startup-relative `+90m`/`+2h` time.
///
/// # Errors
/// Returns an error when `value` has an unsupported or invalid format.
pub fn parse(value: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(absolute) = DateTime::parse_from_rfc3339(value) {
        return Ok(absolute.with_timezone(&Utc));
    }
    if value.starts_with('+') {
        return parse_relative(value);
    }
    parse_local(value)
}

fn parse_relative(value: &str) -> Result<DateTime<Utc>, String> {
    let Some(relative) = value.strip_prefix('+') else {
        return Err("time must be HH:MM, RFC3339, +90m, or +2h".to_owned());
    };
    let (amount, multiplier) = if let Some(minutes) = relative.strip_suffix('m') {
        (minutes, 60_i64)
    } else if let Some(hours) = relative.strip_suffix('h') {
        (hours, 3_600_i64)
    } else {
        return Err("time must be HH:MM, RFC3339, +90m, or +2h".to_owned());
    };
    let amount: i64 = amount
        .parse()
        .map_err(|_| "relative time must contain a number".to_owned())?;
    Utc::now()
        .checked_add_signed(chrono::Duration::seconds(amount.saturating_mul(multiplier)))
        .ok_or_else(|| "relative time is too large".to_owned())
}

fn parse_local(value: &str) -> Result<DateTime<Utc>, String> {
    let local_time = NaiveTime::parse_from_str(value, "%H:%M")
        .map_err(|_| "time must be HH:MM, RFC3339, +90m, or +2h".to_owned())?;
    let today = Local::now().date_naive().and_time(local_time);
    let mut local = match Local.from_local_datetime(&today) {
        LocalResult::Single(value) => value,
        LocalResult::Ambiguous(first, second) => first.min(second),
        LocalResult::None => return Err("local time does not exist today".to_owned()),
    };
    if local <= Local::now() {
        local = local
            .checked_add_days(chrono::Days::new(1))
            .ok_or_else(|| "local time is out of range".to_owned())?;
    }
    Ok(local.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_time_normalizes_to_utc() {
        assert_eq!(
            parse("2026-01-01T00:00:00+02:00").unwrap().to_rfc3339(),
            "2025-12-31T22:00:00+00:00"
        );
    }

    #[test]
    fn relative_and_local_times_are_future() {
        assert!(parse("+2m").unwrap() > Utc::now());
        assert!(parse("23:59").unwrap() > Utc::now());
    }

    #[test]
    fn invalid_time_returns_an_error() {
        assert!(parse("tomorrow").is_err());
        assert!(parse("+1d").is_err());
    }
}
