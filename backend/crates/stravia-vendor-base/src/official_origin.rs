//! Official endpoint checks shared by transport selection and protocol preparation.
use url::Url;

pub(crate) struct OfficialOriginMatcher(&'static str);

pub(crate) const OPENAI: OfficialOriginMatcher = OfficialOriginMatcher("api.openai.com");
pub(crate) const ANTHROPIC: OfficialOriginMatcher = OfficialOriginMatcher("api.anthropic.com");
pub(crate) const GOOGLE: OfficialOriginMatcher =
    OfficialOriginMatcher("generativelanguage.googleapis.com");

impl OfficialOriginMatcher {
    fn matches(&self, url: &Url, scheme: &str) -> bool {
        url.scheme() == scheme
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some_and(|host| {
                host.strip_suffix('.')
                    .unwrap_or(host)
                    .eq_ignore_ascii_case(self.0)
            })
            && url.port_or_known_default() == Some(443)
            && url.fragment().is_none()
    }

    // A concrete endpoint can have query parameters (pagination, API key, etc.).
    pub(crate) fn matches_https(&self, url: &Url) -> bool {
        self.matches(url, "https")
    }

    pub(crate) fn matches_base(&self, base: &str) -> bool {
        Url::parse(base).is_ok_and(|url| {
            self.matches_https(&url)
                && url.query().is_none()
                && matches!(url.path(), "/" | "/v1" | "/v1/")
        })
    }

    pub(crate) fn matches_models(&self, endpoint: &str) -> bool {
        Url::parse(endpoint).is_ok_and(|url| self.matches_https(&url) && url.path() == "/v1/models")
    }
}

pub(crate) fn official_openai_origin(base: &str) -> bool {
    OPENAI.matches_base(base)
}

pub(crate) fn official_openai_transport(base: &str, websocket: Option<&str>) -> bool {
    official_openai_origin(base)
        && websocket.is_none_or(|endpoint| {
            Url::parse(endpoint).is_ok_and(|url| {
                OPENAI.matches(&url, "wss")
                    && url.query().is_none()
                    && url.path() == "/v1/responses"
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_checks_the_actual_endpoint_including_its_path() {
        assert!(ANTHROPIC.matches_models("https://API.ANTHROPIC.COM./v1/models?after_id=a"));
        assert!(!ANTHROPIC.matches_models("http://api.anthropic.com/v1/models"));
        assert!(!OPENAI.matches_models("https://api.openai.com/v1/models-extra"));
        assert!(!OPENAI.matches_models("https://user@api.openai.com/v1/models"));
    }
}
