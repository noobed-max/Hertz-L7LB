pub mod expression;
pub mod matcher;

use std::sync::Arc;

use crate::backend::BackendPool;
use crate::balancer::LoadBalancer;
use crate::core::RequestContext;
use crate::router::matcher::RouteMatcher;
use crate::telemetry::metrics::RouteMetrics;

/// A single route: a matcher + backend pool + balancer strategy.
pub struct Route {
    pub name: String,
    pub matcher: RouteMatcher,
    pub pool: Arc<BackendPool>,
    pub balancer: Box<dyn LoadBalancer>,
    /// Pre-registered metric handles for this route.
    pub metrics: RouteMetrics,
}

/// The routing table. Evaluated top-to-bottom — first match wins.
///
/// Routes are pre-compiled at config load time. Per-request evaluation
/// is zero-allocation (uses `&str` references from `RequestContext`).
pub struct RouteTable {
    routes: Vec<Route>,
}

impl RouteTable {
    pub fn new(routes: Vec<Route>) -> Self {
        Self { routes }
    }

    /// Find the first matching route for a request.
    /// Returns None if no route matches.
    pub fn match_route<'a>(&'a self, ctx: &RequestContext<'_>) -> Option<&'a Route> {
        self.routes
            .iter()
            .find(|route| route.matcher.matches(ctx))
    }

    /// Number of configured routes.
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Get all backend pools (for health checking).
    pub fn all_pools(&self) -> Vec<Arc<BackendPool>> {
        self.routes
            .iter()
            .map(|r| Arc::clone(&r.pool))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::balancer::round_robin::RoundRobin;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::time::Instant;

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    fn make_ctx<'a>(method: &'a str, path: &'a str, headers: &'a hyper::HeaderMap) -> RequestContext<'a> {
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
    fn test_first_match_wins() {
        let pool_api = Arc::new(BackendPool::new(vec![
            Arc::new(Backend::new(0, test_addr(8081), 1)),
        ]));
        let pool_default = Arc::new(BackendPool::new(vec![
            Arc::new(Backend::new(1, test_addr(8082), 1)),
        ]));

        let table = RouteTable::new(vec![
            Route {
                name: "api".to_string(),
                matcher: RouteMatcher::PathPrefix("/api".to_string()),
                pool: pool_api,
                balancer: Box::new(RoundRobin),
                metrics: RouteMetrics::default(),
            },
            Route {
                name: "default".to_string(),
                matcher: RouteMatcher::PathPrefix("/".to_string()),
                pool: pool_default,
                balancer: Box::new(RoundRobin),
                metrics: RouteMetrics::default(),
            },
        ]);

        let headers = hyper::HeaderMap::new();

        // /api/users → should match "api" route
        let ctx = make_ctx("GET", "/api/users", &headers);
        let route = table.match_route(&ctx).unwrap();
        assert_eq!(route.name, "api");

        // /static/image.png → should match "default" route
        let ctx = make_ctx("GET", "/static/image.png", &headers);
        let route = table.match_route(&ctx).unwrap();
        assert_eq!(route.name, "default");
    }

    #[test]
    fn test_no_match() {
        let table = RouteTable::new(vec![]);
        let headers = hyper::HeaderMap::new();
        let ctx = make_ctx("GET", "/anything", &headers);
        assert!(table.match_route(&ctx).is_none());
    }
}
