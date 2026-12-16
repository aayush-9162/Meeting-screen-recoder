//! Small formatting helpers shared by the command line and the desktop app.

use std::time::Duration;

/// `01:02:03`
pub fn format_time(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// `12.3 MB`, `1.25 GB`
pub fn format_size(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 { format!("{:.2} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

/// Peak level (0.0..=1.0) as a 0.0..=1.0 meter position over a `range_db` dB scale.
pub fn level_fraction(level: f32, range_db: f32) -> f32 {
    let db = 20.0 * level.max(1e-6).log10();
    ((db + range_db) / range_db).clamp(0.0, 1.0)
}

/// Shortens text to at most `max` characters, ending in an ellipsis if cut.
pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
        cut.push('\u{2026}');
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(format_time(Duration::from_secs(3723)), "01:02:03");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024 / 2), "1.50 GB");
        assert_eq!(shorten("Meet - abc", 20), "Meet - abc");
        assert_eq!(shorten("Meet - abc-defg-hij", 8), "Meet - \u{2026}");
    }

    #[test]
    fn meter_spans_silence_to_full_scale() {
        assert_eq!(level_fraction(0.0, 48.0), 0.0);
        assert_eq!(level_fraction(1.0, 48.0), 1.0);
        assert!((level_fraction(0.0631, 48.0) - 0.5).abs() < 0.01); // about -24 dB
    }
}
