use crate::io::decoder::comma_separated_header_values;
use crate::model::header::{REFERER, REFERRER_POLICY};
use crate::model::request::Parts;
use crate::model::{HeaderMap, HeaderValue, Uri};
use url::{Host, Url};

pub(super) struct Referrer {
    url: Option<Url>,
    policy: Policy,
}

impl Referrer {
    pub(super) fn new(parts: &mut Parts) -> Self {
        let url = parts
            .headers
            .remove(REFERER)
            .and_then(|value| parse_referrer(&parts.uri, &value));
        Self {
            url,
            policy: Policy::default(),
        }
    }

    pub(super) fn apply(&mut self, parts: &mut Parts) {
        parts.headers.remove(REFERER);
        // Fetch carries the reduced referrer forward through the redirect chain.
        self.url = self
            .url
            .take()
            .and_then(|url| self.policy.apply(url, &parts.uri));
        if let Some(value) = self.url.as_ref().and_then(|url| url.as_str().parse().ok()) {
            parts.headers.insert(REFERER, value);
        }
    }

    pub(super) fn update_policy(&mut self, headers: &HeaderMap) {
        if let Some(policy) = comma_separated_header_values(headers, &REFERRER_POLICY)
            .filter_map(Policy::from_token)
            .last()
        {
            self.policy = policy;
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Policy {
    NoReferrer,
    NoReferrerWhenDowngrade,
    Origin,
    OriginWhenCrossOrigin,
    SameOrigin,
    StrictOrigin,
    #[default]
    StrictOriginWhenCrossOrigin,
    UnsafeUrl,
}

impl Policy {
    fn from_token(token: &[u8]) -> Option<Self> {
        Some(match token {
            b"no-referrer" => Self::NoReferrer,
            b"no-referrer-when-downgrade" => Self::NoReferrerWhenDowngrade,
            b"origin" => Self::Origin,
            b"origin-when-cross-origin" => Self::OriginWhenCrossOrigin,
            b"same-origin" => Self::SameOrigin,
            b"strict-origin" => Self::StrictOrigin,
            b"strict-origin-when-cross-origin" => Self::StrictOriginWhenCrossOrigin,
            b"unsafe-url" => Self::UnsafeUrl,
            _ => return None,
        })
    }

    fn apply(self, mut url: Url, target: &Uri) -> Option<Url> {
        let target = Url::parse(&target.to_string()).ok()?;
        // RFC 9110 forbids sending a secure referrer over unsecured HTTP.
        if url.scheme() == "https" && target.scheme() == "http" {
            return None;
        }
        let same_origin = url.origin() == target.origin();
        let downgrade = is_trustworthy(&url) && !is_trustworthy(&target);
        let origin_only = match self {
            Self::NoReferrer => return None,
            Self::SameOrigin if !same_origin => return None,
            Self::NoReferrerWhenDowngrade
            | Self::StrictOrigin
            | Self::StrictOriginWhenCrossOrigin
                if downgrade =>
            {
                return None;
            }
            Self::Origin | Self::StrictOrigin => true,
            Self::OriginWhenCrossOrigin | Self::StrictOriginWhenCrossOrigin => !same_origin,
            Self::NoReferrerWhenDowngrade | Self::SameOrigin | Self::UnsafeUrl => false,
        };
        if origin_only || url.as_str().len() > 4096 {
            url.set_path("/");
            url.set_query(None);
        }
        Some(url)
    }
}

fn parse_referrer(target: &Uri, value: &HeaderValue) -> Option<Url> {
    let target = Url::parse(&target.to_string()).ok()?;
    let mut url = target.join(value.to_str().ok()?).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_fragment(None);
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    Some(url)
}

fn is_trustworthy(url: &Url) -> bool {
    url.scheme() == "https"
        || match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_referrer_policies() {
        let same: Uri = "https://example.com/target".parse().unwrap();
        let cross: Uri = "https://other.example/target".parse().unwrap();
        let insecure: Uri = "http://other.example/target".parse().unwrap();
        let supplied =
            HeaderValue::from_static("https://user:password@example.com/source?q=1#fragment");
        let url = parse_referrer(&same, &supplied).unwrap();
        let full = Some("https://example.com/source?q=1");
        let origin = Some("https://example.com/");
        for (policy, on_same, on_cross) in [
            (Policy::NoReferrer, None, None),
            (Policy::NoReferrerWhenDowngrade, full, full),
            (Policy::Origin, origin, origin),
            (Policy::OriginWhenCrossOrigin, full, origin),
            (Policy::SameOrigin, full, None),
            (Policy::StrictOrigin, origin, origin),
            (Policy::default(), full, origin),
            (Policy::UnsafeUrl, full, full),
        ] {
            for (target, expected) in [(&same, on_same), (&cross, on_cross), (&insecure, None)] {
                assert_eq!(
                    policy.apply(url.clone(), target).as_ref().map(Url::as_str),
                    expected
                );
            }
        }
        let mut long = url;
        long.set_query(Some(&"a".repeat(4096)));
        assert_eq!(
            Policy::UnsafeUrl
                .apply(long, &same)
                .as_ref()
                .map(Url::as_str),
            origin
        );
        for invalid in ["http://[invalid]/", "data:text/plain,private"] {
            assert!(parse_referrer(&same, &HeaderValue::from_static(invalid)).is_none());
        }
    }

    #[test]
    fn strict_policies_treat_loopback_as_trustworthy() {
        let source = Url::parse("http://127.0.0.1/source").unwrap();
        let target = "http://example.com/".parse().unwrap();
        assert!(Policy::default().apply(source.clone(), &target).is_none());
        assert_eq!(
            Policy::UnsafeUrl.apply(source.clone(), &target),
            Some(source)
        );
    }
}
