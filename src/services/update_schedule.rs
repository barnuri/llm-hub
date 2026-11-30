use std::fmt;
use std::time::{Duration, SystemTime};

const SECONDS_PER_MINUTE: u64 = 60;
const SECONDS_PER_HOUR: u64 = 60 * SECONDS_PER_MINUTE;
const SECONDS_PER_DAY: u64 = 24 * SECONDS_PER_HOUR;
const DAYS_PER_400_YEARS: u64 = 146_097;
pub const DEFAULT_SCHEDULE: &str = "24h";

/// Valid update schedule values, including presets and five-field cron expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateSchedule {
    Every(Duration),
    Cron(Box<CronSchedule>),
}

impl UpdateSchedule {
    pub const PRESETS: [&'static str; 4] = ["1h", "6h", "12h", "24h"];

    /// Parses an hourly preset or a five-field cron expression.
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if let Some(hours) = value
            .strip_suffix('h')
            .and_then(|raw| raw.parse::<u64>().ok())
            && Self::PRESETS.contains(&value)
        {
            return Ok(Self::Every(Duration::from_secs(hours * SECONDS_PER_HOUR)));
        }
        CronSchedule::parse(value)
            .map(Box::new)
            .map(Self::Cron)
            .map_err(|error| {
            format!(
                "invalid update schedule '{value}': {error}; use 1h, 6h, 12h, 24h, or a valid 5-field cron expression"
            )
        })
    }

    /// Returns the next UTC run strictly after `now`.
    pub fn next_after(&self, now: SystemTime) -> Result<SystemTime, String> {
        match self {
            Self::Every(interval) => now
                .checked_add(*interval)
                .ok_or_else(|| "update schedule is outside the supported time range".into()),
            Self::Cron(cron) => cron.next_after(now),
        }
    }

    /// Returns the canonical text stored in config.
    #[cfg(test)]
    #[must_use]
    fn as_str(&self) -> String {
        match self {
            Self::Every(interval) => format!("{}h", interval.as_secs() / SECONDS_PER_HOUR),
            Self::Cron(cron) => cron.to_string(),
        }
    }
}

impl Default for UpdateSchedule {
    fn default() -> Self {
        Self::Every(Duration::from_secs(SECONDS_PER_DAY))
    }
}

/// A parsed five-field cron expression evaluated in UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minute: Field,
    hour: Field,
    day: Field,
    month: Field,
    weekday: Field,
}

impl CronSchedule {
    fn parse(value: &str) -> Result<Self, String> {
        let fields: Vec<&str> = value.split_whitespace().collect();
        if fields.len() != 5 {
            return Err("cron must contain minute, hour, day, month, and weekday".into());
        }
        Ok(Self {
            minute: Field::parse(fields[0], 0, 59, "minute")?,
            hour: Field::parse(fields[1], 0, 23, "hour")?,
            day: Field::parse(fields[2], 1, 31, "day")?,
            month: Field::parse(fields[3], 1, 12, "month")?,
            weekday: Field::parse(fields[4], 0, 7, "weekday")?,
        })
    }

    fn next_after(&self, now: SystemTime) -> Result<SystemTime, String> {
        let now_secs = system_time_unix_secs(now)?;
        let mut candidate = ((now_secs / SECONDS_PER_MINUTE) + 1) * SECONDS_PER_MINUTE;
        let end = candidate
            .checked_add(SECONDS_PER_DAY * 366 * 8)
            .ok_or_else(|| "update schedule is outside the supported time range".to_string())?;
        while candidate <= end {
            let date = Civil::from_unix(candidate);
            if self.matches(&date) {
                return SystemTime::UNIX_EPOCH
                    .checked_add(Duration::from_secs(candidate))
                    .ok_or_else(|| "update schedule is outside the supported time range".into());
            }
            candidate += SECONDS_PER_MINUTE;
        }
        Err("cron has no run in the next eight years".into())
    }

    fn matches(&self, date: &Civil) -> bool {
        let day_matches = match (self.day.any, self.weekday.any) {
            (true, true) => true,
            (true, false) => self.weekday.contains(date.weekday),
            (false, true) => self.day.contains(date.day),
            (false, false) => self.day.contains(date.day) || self.weekday.contains(date.weekday),
        };
        self.minute.contains(date.minute)
            && self.hour.contains(date.hour)
            && day_matches
            && self.month.contains(date.month)
    }
}

impl fmt::Display for CronSchedule {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} {} {} {} {}",
            self.minute.text, self.hour.text, self.day.text, self.month.text, self.weekday.text
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    text: String,
    any: bool,
    values: Vec<u16>,
}

impl Field {
    fn parse(text: &str, min: u16, max: u16, name: &str) -> Result<Self, String> {
        let mut values = Vec::new();
        for part in text.split(',') {
            let (base, step) = parse_step(part, name)?;
            let (start, end) = parse_range(base, min, max, name)?;
            for value in (start..=end).step_by(step) {
                values.push(if name == "weekday" && value == 7 {
                    0
                } else {
                    value
                });
            }
        }
        values.sort_unstable();
        values.dedup();
        if values.is_empty() {
            return Err(format!("{name} does not select a value"));
        }
        Ok(Self {
            text: text.into(),
            any: text == "*",
            values,
        })
    }

    fn contains(&self, value: u16) -> bool {
        self.values.contains(&value)
    }
}

fn parse_step<'a>(part: &'a str, name: &str) -> Result<(&'a str, usize), String> {
    let mut pieces = part.split('/');
    let base = pieces.next().unwrap_or_default();
    let step = match pieces.next() {
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|step| *step > 0)
            .ok_or_else(|| format!("{name} step must be a positive integer"))?,
        None => 1,
    };
    if pieces.next().is_some() {
        return Err(format!("{name} has too many '/' characters"));
    }
    Ok((base, step))
}

fn parse_range(part: &str, min: u16, max: u16, name: &str) -> Result<(u16, u16), String> {
    let mut pieces = part.split('-');
    let start_raw = pieces.next().unwrap_or_default();
    let end_raw = pieces.next();
    if pieces.next().is_some() {
        return Err(format!("{name} has too many '-' characters"));
    }
    if start_raw == "*" && end_raw.is_none() {
        return Ok((min, max));
    }
    let start = start_raw
        .parse::<u16>()
        .map_err(|_| format!("{name} contains a non-number: {start_raw}"))?;
    let end = end_raw
        .map(|raw| {
            raw.parse::<u16>()
                .map_err(|_| format!("{name} contains a non-number: {raw}"))
        })
        .transpose()?
        .unwrap_or(start);
    if start < min || end > max || start > end {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok((start, end))
}

#[derive(Debug, Clone, Copy)]
struct Civil {
    minute: u16,
    hour: u16,
    day: u16,
    month: u16,
    weekday: u16,
}

impl Civil {
    fn from_unix(seconds: u64) -> Self {
        let days = seconds / SECONDS_PER_DAY;
        let seconds_today = seconds % SECONDS_PER_DAY;
        let (year, month, day) = civil_date(i64::try_from(days).expect("Unix days fit in i64"));
        let _ = year;
        Self {
            minute: ((seconds_today % SECONDS_PER_HOUR) / SECONDS_PER_MINUTE) as u16,
            hour: (seconds_today / SECONDS_PER_HOUR) as u16,
            day,
            month,
            weekday: ((days + 4) % 7) as u16,
        }
    }
}

fn civil_date(days: i64) -> (i64, u16, u16) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * i64::try_from(DAYS_PER_400_YEARS).expect("cycle days fit in i64");
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (
        year,
        u16::try_from(month).expect("civil month fits in u16"),
        u16::try_from(day).expect("civil day fits in u16"),
    )
}

fn system_time_unix_secs(time: SystemTime) -> Result<u64, String> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| "update schedule cannot run before the Unix epoch".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn presets_and_cron_parse() {
        assert_eq!(
            UpdateSchedule::parse("6h"),
            Ok(UpdateSchedule::Every(Duration::from_secs(
                6 * SECONDS_PER_HOUR
            )))
        );
        assert_eq!(
            UpdateSchedule::parse("15 */6 * * 1-5").unwrap().as_str(),
            "15 */6 * * 1-5"
        );
    }

    #[test]
    fn invalid_values_explain_the_accepted_format() {
        let error = UpdateSchedule::parse("sometimes").unwrap_err();
        assert!(error.contains("5-field cron expression"), "{error}");
        assert!(UpdateSchedule::parse("* * * *").is_err());
        assert!(UpdateSchedule::parse("60 * * * *").is_err());
    }

    #[test]
    fn next_preset_uses_interval_from_now() {
        let now = at(1_000);
        assert_eq!(
            UpdateSchedule::default().next_after(now),
            Ok(at(1_000 + SECONDS_PER_DAY))
        );
    }

    #[test]
    fn next_cron_runs_at_a_strictly_later_minute() {
        let schedule = UpdateSchedule::parse("0 3 * * *").unwrap();
        let result = schedule.next_after(at(0)).unwrap();
        assert_eq!(result, at(3 * SECONDS_PER_HOUR));
        assert_eq!(
            schedule.next_after(result).unwrap(),
            at(27 * SECONDS_PER_HOUR)
        );
    }

    #[test]
    fn cron_steps_lists_and_sunday_match() {
        assert!(UpdateSchedule::parse("*/15 1,3 1-3 1 0").is_ok());
        let schedule = UpdateSchedule::parse("0 0 * * 7").unwrap();
        assert_eq!(schedule.next_after(at(0)).unwrap(), at(3 * SECONDS_PER_DAY));
    }
}
