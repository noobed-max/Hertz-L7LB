use regex::Regex;

use crate::core::error::{HertzError, HertzResult};
use crate::core::RequestContext;

/// A compiled routing expression.
///
/// Expressions are parsed and compiled at config load time (not per request).
/// At request time, evaluation is a simple enum match with no allocations.
///
/// ## Syntax
///
/// ```text
/// path:/api/v2                           # Path prefix match
/// path_regex:^/users/\d+$                # Regex path match
/// header:X-Region == eu                  # Header equality
/// method:POST                            # HTTP method match
/// query:version == 2                     # Query parameter match
/// method:POST AND path:/upload           # Boolean AND
/// path:/api OR path:/v2                  # Boolean OR
/// NOT method:DELETE                      # Boolean NOT
/// (method:POST AND path:/api) OR path:/health  # Parenthesized groups
/// ```
#[derive(Debug, Clone)]
pub enum CompiledExpr {
    PathPrefix(String),
    PathRegex(Regex),
    HeaderEquals { name: String, value: String },
    MethodEquals(String),
    QueryEquals { name: String, value: String },
    And(Box<CompiledExpr>, Box<CompiledExpr>),
    Or(Box<CompiledExpr>, Box<CompiledExpr>),
    Not(Box<CompiledExpr>),
    True,
}

impl CompiledExpr {
    /// Evaluate the expression against a request context. Zero allocation.
    pub fn evaluate(&self, ctx: &RequestContext<'_>) -> bool {
        match self {
            CompiledExpr::PathPrefix(prefix) => {
                let path = ctx.path.split('?').next().unwrap_or(ctx.path);
                path.starts_with(prefix.as_str())
            }
            CompiledExpr::PathRegex(regex) => {
                let path = ctx.path.split('?').next().unwrap_or(ctx.path);
                regex.is_match(path)
            }
            CompiledExpr::HeaderEquals { name, value } => {
                ctx.header_value(name)
                    .map(|v| v == value.as_str())
                    .unwrap_or(false)
            }
            CompiledExpr::MethodEquals(method) => {
                ctx.method.eq_ignore_ascii_case(method)
            }
            CompiledExpr::QueryEquals { name, value } => {
                ctx.query_param(name)
                    .map(|v| v == value.as_str())
                    .unwrap_or(false)
            }
            CompiledExpr::And(left, right) => {
                left.evaluate(ctx) && right.evaluate(ctx)
            }
            CompiledExpr::Or(left, right) => {
                left.evaluate(ctx) || right.evaluate(ctx)
            }
            CompiledExpr::Not(inner) => !inner.evaluate(ctx),
            CompiledExpr::True => true,
        }
    }
}

/// Parse and compile an expression string into a CompiledExpr.
///
/// This is called once per route at config load time.
pub fn compile_expression(input: &str) -> HertzResult<CompiledExpr> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(CompiledExpr::True);
    }
    parse_or_expr(input).map(|(expr, _rest)| expr)
}

/// Parse an OR expression (lowest precedence).
fn parse_or_expr(input: &str) -> HertzResult<(CompiledExpr, &str)> {
    let (mut left, mut rest) = parse_and_expr(input)?;

    loop {
        let trimmed = rest.trim_start();
        if let Some(after_or) = trimmed.strip_prefix("OR ") {
            let (right, new_rest) = parse_and_expr(after_or.trim_start())?;
            left = CompiledExpr::Or(Box::new(left), Box::new(right));
            rest = new_rest;
        } else {
            break;
        }
    }

    Ok((left, rest))
}

/// Parse an AND expression.
fn parse_and_expr(input: &str) -> HertzResult<(CompiledExpr, &str)> {
    let (mut left, mut rest) = parse_not_expr(input)?;

    loop {
        let trimmed = rest.trim_start();
        if let Some(after_and) = trimmed.strip_prefix("AND ") {
            let (right, new_rest) = parse_not_expr(after_and.trim_start())?;
            left = CompiledExpr::And(Box::new(left), Box::new(right));
            rest = new_rest;
        } else {
            break;
        }
    }

    Ok((left, rest))
}

/// Parse a NOT expression.
fn parse_not_expr(input: &str) -> HertzResult<(CompiledExpr, &str)> {
    let trimmed = input.trim_start();
    if let Some(after_not) = trimmed.strip_prefix("NOT ") {
        let (inner, rest) = parse_atom(after_not.trim_start())?;
        Ok((CompiledExpr::Not(Box::new(inner)), rest))
    } else {
        parse_atom(trimmed)
    }
}

/// Parse an atomic expression (leaf node or parenthesized group).
fn parse_atom(input: &str) -> HertzResult<(CompiledExpr, &str)> {
    let trimmed = input.trim_start();

    // Parenthesized group
    if trimmed.starts_with('(') {
        let inner = &trimmed[1..];
        let (expr, rest) = parse_or_expr(inner)?;
        let rest = rest.trim_start();
        if let Some(after_paren) = rest.strip_prefix(')') {
            return Ok((expr, after_paren));
        } else {
            return Err(HertzError::ExpressionParse(
                "Missing closing parenthesis".to_string(),
            ));
        }
    }

    // path:/prefix
    if let Some(path) = trimmed.strip_prefix("path:") {
        let (value, rest) = take_until_keyword(path);
        return Ok((CompiledExpr::PathPrefix(value.to_string()), rest));
    }

    // path_regex:pattern
    if let Some(pattern) = trimmed.strip_prefix("path_regex:") {
        let (value, rest) = take_until_keyword(pattern);
        let regex = Regex::new(value).map_err(|e| {
            HertzError::ExpressionParse(format!("Invalid regex '{}': {}", value, e))
        })?;
        return Ok((CompiledExpr::PathRegex(regex), rest));
    }

    // header:Name == value
    if let Some(header_part) = trimmed.strip_prefix("header:") {
        if let Some((name, value)) = parse_equals(header_part) {
            let (val, rest) = take_until_keyword(value);
            return Ok((
                CompiledExpr::HeaderEquals {
                    name: name.trim().to_string(),
                    value: val.trim().to_string(),
                },
                rest,
            ));
        }
        return Err(HertzError::ExpressionParse(format!(
            "Invalid header expression: '{}'",
            header_part
        )));
    }

    // method:GET
    if let Some(method) = trimmed.strip_prefix("method:") {
        let (value, rest) = take_until_keyword(method);
        return Ok((CompiledExpr::MethodEquals(value.to_string()), rest));
    }

    // query:param == value
    if let Some(query_part) = trimmed.strip_prefix("query:") {
        if let Some((name, value)) = parse_equals(query_part) {
            let (val, rest) = take_until_keyword(value);
            return Ok((
                CompiledExpr::QueryEquals {
                    name: name.trim().to_string(),
                    value: val.trim().to_string(),
                },
                rest,
            ));
        }
        return Err(HertzError::ExpressionParse(format!(
            "Invalid query expression: '{}'",
            query_part
        )));
    }

    Err(HertzError::ExpressionParse(format!(
        "Unexpected token: '{}'",
        trimmed
    )))
}

/// Split on ` == ` returning (left, right).
fn parse_equals(input: &str) -> Option<(&str, &str)> {
    let idx = input.find(" == ")?;
    Some((&input[..idx], &input[idx + 4..]))
}

/// Take characters until we hit a keyword (AND, OR, NOT, ')') or end of string.
fn take_until_keyword(input: &str) -> (&str, &str) {
    // Find the first occurrence of a keyword boundary
    let keywords = [" AND ", " OR ", " NOT ", ")"];
    let mut min_idx = input.len();

    for kw in &keywords {
        if let Some(idx) = input.find(kw) {
            if idx < min_idx {
                min_idx = idx;
            }
        }
    }

    let value = input[..min_idx].trim_end();
    let rest = &input[min_idx..];
    (value, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    fn make_ctx_with_headers<'a>(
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
    fn test_path_prefix() {
        let expr = compile_expression("path:/api").unwrap();
        let headers = hyper::HeaderMap::new();
        let ctx = make_ctx_with_headers("GET", "/api/users", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/static/foo", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_path_regex() {
        let expr = compile_expression(r"path_regex:^/users/\d+$").unwrap();
        let headers = hyper::HeaderMap::new();

        let ctx = make_ctx_with_headers("GET", "/users/123", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/users/abc", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_method_match() {
        let expr = compile_expression("method:POST").unwrap();
        let headers = hyper::HeaderMap::new();

        let ctx = make_ctx_with_headers("POST", "/api", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/api", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_header_match() {
        let expr = compile_expression("header:X-Region == eu").unwrap();

        let mut headers = hyper::HeaderMap::new();
        headers.insert("X-Region", "eu".parse().unwrap());
        let ctx = make_ctx_with_headers("GET", "/", &headers);
        assert!(expr.evaluate(&ctx));

        let mut headers2 = hyper::HeaderMap::new();
        headers2.insert("X-Region", "us".parse().unwrap());
        let ctx = make_ctx_with_headers("GET", "/", &headers2);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_query_match() {
        let expr = compile_expression("query:version == 2").unwrap();
        let headers = hyper::HeaderMap::new();

        let ctx = make_ctx_with_headers("GET", "/api?version=2", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/api?version=3", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_and_expression() {
        let expr = compile_expression("method:POST AND path:/upload").unwrap();
        let headers = hyper::HeaderMap::new();

        let ctx = make_ctx_with_headers("POST", "/upload/file", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/upload/file", &headers);
        assert!(!expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("POST", "/download/file", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_or_expression() {
        let expr = compile_expression("path:/api OR path:/v2").unwrap();
        let headers = hyper::HeaderMap::new();

        let ctx = make_ctx_with_headers("GET", "/api/users", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/v2/users", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("GET", "/static/foo", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_not_expression() {
        let expr = compile_expression("NOT method:DELETE").unwrap();
        let headers = hyper::HeaderMap::new();

        let ctx = make_ctx_with_headers("GET", "/api", &headers);
        assert!(expr.evaluate(&ctx));

        let ctx = make_ctx_with_headers("DELETE", "/api", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_complex_expression() {
        let expr =
            compile_expression("(method:POST AND path:/api) OR path:/health").unwrap();
        let headers = hyper::HeaderMap::new();

        // POST /api → true (left side of OR)
        let ctx = make_ctx_with_headers("POST", "/api/users", &headers);
        assert!(expr.evaluate(&ctx));

        // GET /health → true (right side of OR)
        let ctx = make_ctx_with_headers("GET", "/health", &headers);
        assert!(expr.evaluate(&ctx));

        // GET /api → false (POST required on left, /health not matched on right)
        let ctx = make_ctx_with_headers("GET", "/api", &headers);
        assert!(!expr.evaluate(&ctx));
    }

    #[test]
    fn test_empty_expression() {
        let expr = compile_expression("").unwrap();
        let headers = hyper::HeaderMap::new();
        let ctx = make_ctx_with_headers("GET", "/anything", &headers);
        assert!(expr.evaluate(&ctx));
    }

    #[test]
    fn test_invalid_expression() {
        assert!(compile_expression("invalid_token").is_err());
    }

    #[test]
    fn test_invalid_regex() {
        assert!(compile_expression("path_regex:[invalid").is_err());
    }
}
