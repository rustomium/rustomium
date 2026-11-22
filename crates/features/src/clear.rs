//! Clear browsing data (FEA-017): what to delete and over which time range.
//! The browser carries it out (history, cookies through the network
//! service and the cookie store, site data through the storage service).

/// The time range of a clear request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeRange {
    /// The last hour.
    Hour,
    /// The last 24 hours.
    Day,
    /// The last 7 days.
    Week,
    /// The last 4 weeks.
    FourWeeks,
    /// Everything.
    All,
}

impl TimeRange {
    /// Parses the value used in `rustomium://settings` forms.
    pub fn parse(s: &str) -> Option<TimeRange> {
        Some(match s {
            "hour" => TimeRange::Hour,
            "day" => TimeRange::Day,
            "week" => TimeRange::Week,
            "4weeks" => TimeRange::FourWeeks,
            "all" => TimeRange::All,
            _ => return None,
        })
    }

    /// The start of the range (ms since the epoch) at `now`; `None` for all time.
    pub fn since(self, now_ms: i64) -> Option<i64> {
        const HOUR: i64 = 3_600_000;
        match self {
            TimeRange::Hour => Some(now_ms - HOUR),
            TimeRange::Day => Some(now_ms - 24 * HOUR),
            TimeRange::Week => Some(now_ms - 7 * 24 * HOUR),
            TimeRange::FourWeeks => Some(now_ms - 28 * 24 * HOUR),
            TimeRange::All => None,
        }
    }
}

/// What to clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearRequest {
    /// The range.
    pub range: TimeRange,
    /// Browsing history.
    pub history: bool,
    /// Cookies.
    pub cookies: bool,
    /// Site storage (`localStorage`, IndexedDB, Cache API).
    pub site_data: bool,
    /// Cached files: the HTTP cache (the network service's memory tier and
    /// the profile's disk cache, NET-003).
    pub cache: bool,
}

impl ClearRequest {
    /// Parses a `rustomium://settings/clear?range=..&history=1&...` query.
    pub fn from_query(query: &str) -> Option<ClearRequest> {
        let mut req = ClearRequest {
            range: TimeRange::Hour,
            history: false,
            cookies: false,
            site_data: false,
            cache: false,
        };
        let mut range = None;
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let on = matches!(v, "1" | "on" | "true");
            match k {
                "range" => range = TimeRange::parse(v),
                "history" => req.history = on,
                "cookies" => req.cookies = on,
                "site_data" => req.site_data = on,
                "cache" => req.cache = on,
                _ => {}
            }
        }
        req.range = range?;
        Some(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_requests() {
        let r = ClearRequest::from_query("range=day&history=on&cookies=1").unwrap();
        assert_eq!(r.range, TimeRange::Day);
        assert!(r.history && r.cookies && !r.site_data);
        assert_eq!(
            TimeRange::Day.since(100_000_000),
            Some(100_000_000 - 86_400_000)
        );
        assert_eq!(TimeRange::All.since(5), None);
        assert!(ClearRequest::from_query("history=on").is_none());
    }
}
