use crate::core::RequestContext;
use crate::router::expression::CompiledExpr;

/// Pre-compiled route matcher.
///
/// Matchers are compiled once at config load time. At request time,
/// only fast comparisons run — no parsing or allocation.
pub enum RouteMatcher {
    /// Simple path prefix match (e.g. "/api").
    PathPrefix(String),
    /// Full expression-based matching (compiled from DSL).
    Expression(CompiledExpr),
    /// Match everything (catch-all).
    CatchAll,
}

impl RouteMatcher {
    /// Evaluate this matcher against a request context. Zero allocation.
    pub fn matches(&self, ctx: &RequestContext<'_>) -> bool {
        match self {
            RouteMatcher::PathPrefix(prefix) => {
                // Strip query string for path matching
                let path = ctx.path.split('?').next().unwrap_or(ctx.path);
                path.starts_with(prefix.as_str())
            }
            RouteMatcher::Expression(expr) => expr.evaluate(ctx),
            RouteMatcher::CatchAll => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    fn make_ctx<'a>(
        method: &'a str,
        path: &'a str,
        headers: &'a hyper::HeaderMap,
    ) -> RequestContext<'a> {
        RequestContext {
            method,
            path,
            headers,
            client_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            request_id: uuid::Uuid::new_v4(),
            start_time: Instant::now(),
        }
    }

    #[test]
    fn test_path_prefix_matcher() {
        let matcher = RouteMatcher::PathPrefix("/api".to_string());
        let headers = hyper::HeaderMap::new();

        assert!(matcher.matches(&make_ctx("GET", "/api/users", &headers)));
        assert!(matcher.matches(&make_ctx("GET", "/api", &headers)));
        assert!(!matcher.matches(&make_ctx("GET", "/static/foo", &headers)));
    }

    #[test]
    fn test_path_prefix_with_query_string() {
        let matcher = RouteMatcher::PathPrefix("/api".to_string());
        let headers = hyper::HeaderMap::new();

        assert!(matcher.matches(&make_ctx("GET", "/api/users?page=1", &headers)));
    }

    #[test]
    fn test_catch_all() {
        let matcher = RouteMatcher::CatchAll;
        let headers = hyper::HeaderMap::new();

        assert!(matcher.matches(&make_ctx("GET", "/anything", &headers)));
        assert!(matcher.matches(&make_ctx("POST", "/", &headers)));
    }
}
