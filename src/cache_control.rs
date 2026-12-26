//! The `Cache-Control` directives the cache acts on.
use axum::http::{HeaderValue, header::GetAll};

#[derive(Debug, Default, PartialEq)]
pub struct CacheControl {
    pub no_store: bool,
    pub no_cache: bool,
    private: bool,
    max_age: Option<u64>,
    s_maxage: Option<u64>,
}

impl CacheControl {
    /// A directive that cannot be read is skipped, and the others still count.
    pub fn of(headers: GetAll<'_, HeaderValue>) -> Self {
        let mut parsed = Self::default();
        for directive in headers.iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')) {
            let (name, value) = directive.split_once('=').unwrap_or((directive, ""));
            let seconds = || value.trim().parse::<u32>().ok().map(u64::from);
            match name.trim().to_ascii_lowercase().as_str() {
                "no-store" => parsed.no_store = true,
                "no-cache" => parsed.no_cache = true,
                "private" => parsed.private = true,
                "max-age" => parsed.max_age = seconds(),
                "s-maxage" => parsed.s_maxage = seconds(),
                _ => {}
            }
        }
        parsed
    }

    /// How many seconds an upstream's answer is fresh, or `None` if it must not be cached. An upstream that opts out
    /// always wins, then the caller's `ttl`, then `s-maxage`, `max-age` and the default.
    pub fn ttl(&self, route: Option<u64>, default: u64) -> Option<u64> {
        if self.no_store || self.no_cache || self.private {
            return None;
        }
        route.or_else(|| self.s_maxage.or(self.max_age).or(Some(default)).filter(|seconds| *seconds > 0))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, header::CACHE_CONTROL};

    use super::*;

    fn ttl(values: &[&str], route: Option<u64>) -> Option<u64> {
        let headers: HeaderMap = values.iter().map(|v| (CACHE_CONTROL, v.parse().unwrap())).collect();
        CacheControl::of(headers.get_all(CACHE_CONTROL)).ttl(route, 45)
    }

    #[test]
    fn resolve_ttl_uses_max_age_from_upstream() {
        assert_eq!(ttl(&["max-age=120"], None), Some(120));
    }

    #[test]
    fn resolve_ttl_falls_back_to_default_when_no_directive() {
        assert_eq!(ttl(&[], None), Some(45));
        assert_eq!(ttl(&["public, max-age=soon"], None), Some(45));
    }

    #[test]
    fn resolve_ttl_returns_none_when_upstream_opts_out() {
        for directive in ["no-store", "no-cache", "private", "max-age=9, No-Store", r#"private="a, b", max-age=9"#] {
            assert_eq!(ttl(&[directive], None), None, "{directive}");
        }
        assert_eq!(ttl(&["max-age=9", "no-store"], None), None, "in a second header");
    }

    #[test]
    fn resolve_ttl_upstream_opt_out_wins_over_route_ttl() {
        assert_eq!(ttl(&["no-store"], Some(300)), None);
    }

    #[test]
    fn resolve_ttl_prefers_s_maxage_over_max_age() {
        assert_eq!(ttl(&["max-age=10, s-maxage=60"], None), Some(60));
    }

    #[test]
    fn resolve_ttl_route_ttl_beats_upstream_max_age() {
        assert_eq!(ttl(&["s-maxage=30"], Some(300)), Some(300));
    }

    #[test]
    fn resolve_ttl_max_age_zero_is_not_cached() {
        assert_eq!(ttl(&["max-age=0"], None), None);
    }
}
