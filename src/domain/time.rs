//! `TimeRange` — the one place where a silent wrong answer is possible.
//!
//! Semantics are pinned: the interval is **half-open** `[start, end)`.
//! "minute 3 to minute 5" is `03:00` → `05:00`, exactly 120.000 seconds.

use std::fmt;
use std::time::Duration;

/// A half-open media interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    pub start: Duration,
    pub end: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeError {
    #[error("empty timestamp")]
    Empty,
    #[error("timestamp `{0}` has more than three colon-separated parts")]
    TooManyParts(String),
    #[error("timestamp `{0}` contains a non-numeric part")]
    NotNumeric(String),
    #[error("timestamp `{0}` has a fractional part that is not the last component")]
    FractionNotLast(String),
    #[error("timestamp `{0}` has a minutes or seconds component of 60 or more")]
    OutOfRange(String),
    #[error("range end ({end}) is at or before range start ({start})")]
    EmptyRange { start: String, end: String },
}

impl TimeRange {
    /// Build a range from optional textual bounds.
    ///
    /// * both absent → `None` (the whole media)
    /// * `end` alone → starts at zero
    /// * `start` alone → runs to the end
    pub fn parse(start: Option<&str>, end: Option<&str>) -> Result<Option<Self>, TimeError> {
        let start = match start {
            Some(s) if !s.trim().is_empty() => parse_timestamp(s)?,
            _ => Duration::ZERO,
        };
        let end = match end {
            Some(s) if !s.trim().is_empty() => Some(parse_timestamp(s)?),
            _ => None,
        };

        if let Some(end) = end
            && end <= start
        {
            return Err(TimeError::EmptyRange {
                start: format_duration(start),
                end: format_duration(end),
            });
        }

        if start.is_zero() && end.is_none() {
            return Ok(None);
        }
        Ok(Some(Self { start, end }))
    }

    /// Length of the interval, when the end is known.
    pub fn duration(&self) -> Option<Duration> {
        self.end.map(|end| end.saturating_sub(self.start))
    }

    /// Validate against the real duration of the media.
    pub fn validate_against(&self, media: Duration) -> Result<(), TimeError> {
        if self.start >= media {
            return Err(TimeError::EmptyRange {
                start: format_duration(self.start),
                end: format_duration(media),
            });
        }
        if let Some(end) = self.end
            && end > media
        {
            return Err(TimeError::EmptyRange {
                start: format_duration(self.start),
                end: format_duration(media),
            });
        }
        Ok(())
    }

    /// `HH:MM:SS.mmm` for the start bound.
    pub fn start_text(&self) -> String {
        format_duration(self.start)
    }

    /// `HH:MM:SS.mmm` for the end bound, when present.
    pub fn end_text(&self) -> Option<String> {
        self.end.map(format_duration)
    }
}

/// Parse `SS`, `SS.mmm`, `MM:SS`, `HH:MM:SS`, `HH:MM:SS.mmm`.
pub fn parse_timestamp(raw: &str) -> Result<Duration, TimeError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(TimeError::Empty);
    }

    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() > 3 {
        return Err(TimeError::TooManyParts(text.to_string()));
    }

    let mut seconds_total = 0f64;
    let multipliers = [1.0, 60.0, 3600.0];
    let count = parts.len();

    for (index, part) in parts.iter().enumerate() {
        let is_last = index + 1 == count;
        let is_leading = index == 0;
        let value: f64 = part
            .parse()
            .map_err(|_| TimeError::NotNumeric(text.to_string()))?;
        if value < 0.0 {
            return Err(TimeError::NotNumeric(text.to_string()));
        }
        if !is_last && value.fract() != 0.0 {
            return Err(TimeError::FractionNotLast(text.to_string()));
        }
        // Only the leading component may reach 60: it carries hours or minutes.
        if !is_leading && value >= 60.0 {
            return Err(TimeError::OutOfRange(text.to_string()));
        }
        seconds_total += value * multipliers[count - 1 - index];
    }

    Ok(Duration::from_secs_f64(seconds_total))
}

/// `HH:MM:SS.mmm`, the form `ffmpeg` accepts everywhere.
pub fn format_duration(duration: Duration) -> String {
    let total_ms = duration.as_millis();
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms % 3_600_000) / 60_000;
    let seconds = (total_ms % 60_000) / 1000;
    let millis = total_ms % 1000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

impl fmt::Display for TimeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.end {
            Some(end) => write!(
                f,
                "[{}, {})",
                format_duration(self.start),
                format_duration(end)
            ),
            None => write!(f, "[{}, end)", format_duration(self.start)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(value: f64) -> Duration {
        Duration::from_secs_f64(value)
    }

    #[test]
    fn parses_bare_seconds() {
        assert_eq!(parse_timestamp("90").unwrap(), secs(90.0));
        assert_eq!(parse_timestamp("0").unwrap(), Duration::ZERO);
    }

    #[test]
    fn parses_fractional_seconds() {
        assert_eq!(parse_timestamp("1.5").unwrap(), secs(1.5));
        assert_eq!(parse_timestamp("0.001").unwrap(), Duration::from_millis(1));
    }

    #[test]
    fn parses_minutes_and_hours() {
        assert_eq!(parse_timestamp("03:00").unwrap(), secs(180.0));
        assert_eq!(parse_timestamp("01:02:03").unwrap(), secs(3723.0));
        assert_eq!(parse_timestamp("01:02:03.250").unwrap(), secs(3723.25));
    }

    #[test]
    fn rejects_more_than_three_parts() {
        assert!(matches!(
            parse_timestamp("1:2:3:4"),
            Err(TimeError::TooManyParts(_))
        ));
    }

    #[test]
    fn rejects_non_numeric() {
        assert!(matches!(
            parse_timestamp("abc"),
            Err(TimeError::NotNumeric(_))
        ));
        assert!(matches!(
            parse_timestamp("1:xx"),
            Err(TimeError::NotNumeric(_))
        ));
    }

    #[test]
    fn rejects_fraction_outside_last_component() {
        assert!(matches!(
            parse_timestamp("1.5:00"),
            Err(TimeError::FractionNotLast(_))
        ));
    }

    #[test]
    fn rejects_minutes_or_seconds_at_sixty() {
        assert!(matches!(
            parse_timestamp("01:60"),
            Err(TimeError::OutOfRange(_))
        ));
        assert!(matches!(
            parse_timestamp("01:60:00"),
            Err(TimeError::OutOfRange(_))
        ));
    }

    #[test]
    fn empty_input_is_an_error() {
        assert_eq!(parse_timestamp("   "), Err(TimeError::Empty));
    }

    #[test]
    fn minute_three_to_five_is_exactly_120_seconds() {
        let range = TimeRange::parse(Some("03:00"), Some("05:00"))
            .unwrap()
            .expect("range");
        assert_eq!(range.start, secs(180.0));
        assert_eq!(range.end, Some(secs(300.0)));
        assert_eq!(range.duration(), Some(secs(120.0)));
    }

    #[test]
    fn end_alone_starts_at_zero() {
        let range = TimeRange::parse(None, Some("10")).unwrap().expect("range");
        assert_eq!(range.start, Duration::ZERO);
        assert_eq!(range.end, Some(secs(10.0)));
    }

    #[test]
    fn start_alone_runs_to_the_end() {
        let range = TimeRange::parse(Some("10"), None).unwrap().expect("range");
        assert_eq!(range.start, secs(10.0));
        assert_eq!(range.end, None);
    }

    #[test]
    fn no_bounds_means_whole_media() {
        assert_eq!(TimeRange::parse(None, None).unwrap(), None);
        assert_eq!(TimeRange::parse(Some(""), Some("  ")).unwrap(), None);
    }

    #[test]
    fn end_at_or_before_start_is_rejected() {
        assert!(matches!(
            TimeRange::parse(Some("10"), Some("10")),
            Err(TimeError::EmptyRange { .. })
        ));
        assert!(matches!(
            TimeRange::parse(Some("10"), Some("5")),
            Err(TimeError::EmptyRange { .. })
        ));
    }

    #[test]
    fn formats_as_ffmpeg_timestamp() {
        assert_eq!(format_duration(secs(3723.25)), "01:02:03.250");
        assert_eq!(format_duration(Duration::ZERO), "00:00:00.000");
        assert_eq!(format_duration(secs(120.0)), "00:02:00.000");
    }

    #[test]
    fn validates_against_media_duration() {
        let range = TimeRange::parse(Some("03:00"), Some("05:00"))
            .unwrap()
            .expect("range");
        assert!(range.validate_against(secs(600.0)).is_ok());
        assert!(range.validate_against(secs(200.0)).is_err());
        assert!(range.validate_against(secs(100.0)).is_err());
    }
}
