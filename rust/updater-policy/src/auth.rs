use crate::JS_SPACE;
use regex::Regex;
use std::sync::LazyLock;

pub struct GithubFeed {
    pub provider: &'static str,
    pub owner: &'static str,
    pub repo: &'static str,
    pub private: bool,
}

pub const GITHUB_FEED: GithubFeed = GithubFeed {
    provider: "github",
    owner: "Coke1120",
    repo: "Morrow-Mail",
    private: false,
};

/// The caller supplies the error message and effective numeric HTTP status, if present.
pub fn explain_update_error(message: &str, status: Option<f64>) -> String {
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"gh[pousr]_[A-Za-z0-9_]+").unwrap());
    static PAT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"github_pat_[A-Za-z0-9_]+").unwrap());
    static BEARER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(?i-u:Bearer)[{JS_SPACE}]+[^{JS_SPACE}]+")).unwrap()
    });
    static STATUS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"(?:\A|(?i-u:HTTP)[^0-9]*|(?i-u:status(?:Code)?)[{JS_SPACE}:=]+)(401|403|429)(?-u:\b)"
        ))
        .unwrap()
    });
    static RATE_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u:rate)[^\r\n\x{2028}\x{2029}\x{10000}-\x{10ffff}]?(?i-u:limit)|(?i-u:secondary rate|abuse detection)").unwrap()
    });
    static BLOCKED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u:Unauthorized|Forbidden|Bad credentials|authentication token)").unwrap()
    });

    let text = TOKEN.replace_all(message, "[token]");
    let text = PAT.replace_all(&text, "[token]");
    let text = BEARER.replace_all(&text, "Bearer [token]");
    let status = status.filter(|n| *n != 0.0 && !n.is_nan()).or_else(|| {
        STATUS
            .captures(&text)
            .and_then(|captures| captures[1].parse().ok())
    });
    if status == Some(429.0) || RATE_LIMIT.is_match(&text) {
        "GitHub is limiting update requests. Try again later. Public updates do not require a GitHub token.".into()
    } else if matches!(status, Some(401.0 | 403.0)) || BLOCKED.is_match(&text) {
        "The public GitHub update request was blocked. Try again later or check your network/proxy. No GitHub token is required.".into()
    } else if text.is_empty() {
        "Update failed.".into()
    } else {
        text.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_each_token_and_preserves_status_precedence() {
        assert_eq!(
            explain_update_error("ghp_fixture github_pat_fixture bearer\u{feff}opaque", None),
            "[token] [token] Bearer [token]"
        );
        assert_eq!(explain_update_error("HTTP 401", Some(500.0)), "HTTP 401");
    }
}
