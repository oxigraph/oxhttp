use crate::model::header::STRICT_TRANSPORT_SECURITY;
use crate::model::uri::Scheme;
use crate::model::{HeaderMap, Uri};
use crate::utils::invalid_input_error;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Result;
use std::str;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use url::Host;

#[derive(Default)]
pub(super) struct Hsts {
    policies: Mutex<HashMap<String, Policy>>,
}

struct Policy {
    learned_at: Instant,
    max_age: Duration,
    include_subdomains: bool,
}

impl Hsts {
    pub(super) fn learn(&self, uri: &Uri, headers: &HeaderMap) {
        if uri.scheme() != Some(&Scheme::HTTPS) {
            return;
        }
        // HeaderMap::get returns the first value when the field is repeated.
        let Some((max_age, include_subdomains)) = headers
            .get(STRICT_TRANSPORT_SECURITY)
            .and_then(|value| parse_policy(value.as_bytes()))
        else {
            return;
        };
        let Some(domain) = uri.host().and_then(domain_name) else {
            return;
        };
        let mut policies = self.active_policies();
        if max_age.is_zero() {
            policies.remove(&domain);
        } else {
            policies.insert(
                domain,
                Policy {
                    learned_at: Instant::now(),
                    max_age,
                    include_subdomains,
                },
            );
        }
    }

    pub(super) fn upgrade(&self, uri: Uri) -> Result<Uri> {
        if uri.scheme() != Some(&Scheme::HTTP)
            || !uri.host().is_some_and(|host| self.applies_to(host))
        {
            return Ok(uri);
        }
        let mut parts = uri.into_parts();
        parts.scheme = Some(Scheme::HTTPS);
        if let Some(authority) = parts
            .authority
            .as_mut()
            .filter(|authority| authority.port_u16() == Some(80))
        {
            // A parsed port always follows a colon. Keep the rest of the authority intact.
            let (host, _) = authority.as_str().rsplit_once(':').unwrap();
            *authority = format!("{host}:443").parse().map_err(invalid_input_error)?;
        }
        Uri::from_parts(parts).map_err(invalid_input_error)
    }

    fn applies_to(&self, host: &str) -> bool {
        let policies = self.active_policies();
        if policies.is_empty() {
            return false;
        }
        let Some(domain) = domain_name(host) else {
            return false;
        };
        policies.contains_key(&domain)
            || domain.match_indices('.').any(|(dot, _)| {
                policies
                    .get(&domain[dot + 1..])
                    .is_some_and(|policy| policy.include_subdomains)
            })
    }

    fn active_policies(&self) -> MutexGuard<'_, HashMap<String, Policy>> {
        let mut policies = self.policies.lock().unwrap();
        let now = Instant::now();
        policies.retain(|_, policy| now.duration_since(policy.learned_at) < policy.max_age);
        policies
    }
}

fn domain_name(host: &str) -> Option<String> {
    let host = host.strip_suffix('.').unwrap_or(host);
    // Exclude IP addresses, including alternate IPv4 spellings. Only fold ASCII case
    // so the policy key matches the DNS name the client actually uses.
    match Host::parse(host).ok()? {
        Host::Domain(domain) if domain.eq_ignore_ascii_case(host) => Some(domain),
        _ => None,
    }
}

fn parse_policy(mut input: &[u8]) -> Option<(Duration, bool)> {
    let mut max_age = None;
    let mut include_subdomains = false;
    let mut seen = HashSet::new();
    while !input.is_empty() {
        let (name, rest) = split_token(trim_ows(input));
        let (value, rest) = match trim_ows(rest) {
            [b'=', rest @ ..] if !name.is_empty() => {
                let (value, rest) = split_value(trim_ows(rest))?;
                (Some(value), trim_ows(rest))
            }
            rest => (None, rest),
        };
        input = match rest {
            [] => rest,
            [b';', rest @ ..] => rest,
            _ => return None,
        };
        if name.is_empty() {
            continue;
        }

        let name = name.to_ascii_lowercase();
        match (name.as_slice(), value.as_deref()) {
            (b"max-age", Some(value)) => {
                let value = str::from_utf8(value).ok()?;
                if value.starts_with('+') {
                    return None;
                }
                let seconds = value.parse::<u64>().ok()?;
                max_age = Some(Duration::from_secs(seconds));
            }
            (b"includesubdomains", None) => include_subdomains = true,
            (b"max-age" | b"includesubdomains", _) => return None,
            _ => {}
        }
        if !seen.insert(name) {
            return None;
        }
    }
    Some((max_age?, include_subdomains))
}

fn trim_ows(mut input: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = input {
        input = rest;
    }
    input
}

fn split_token(input: &[u8]) -> (&[u8], &[u8]) {
    let len = input
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_\x60|~".contains(byte))
        .count();
    input.split_at(len)
}

fn split_value(input: &[u8]) -> Option<(Cow<'_, [u8]>, &[u8])> {
    let Some(rest) = input.strip_prefix(b"\"") else {
        let (token, rest) = split_token(input);
        return (!token.is_empty()).then_some((Cow::Borrowed(token), rest));
    };
    let mut bytes = rest.iter();
    let mut quoted = Vec::new();
    while let Some(&byte) = bytes.next() {
        match byte {
            b'"' => return Some((Cow::Owned(quoted), bytes.as_slice())),
            b'\\' => quoted.push(*bytes.next()?),
            _ => quoted.push(byte),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HeaderValue;

    fn learn(hsts: &Hsts, uri: &str, values: &[&'static str]) {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(STRICT_TRANSPORT_SECURITY, HeaderValue::from_static(value));
        }
        hsts.learn(&uri.parse().unwrap(), &headers);
    }

    #[test]
    fn parses_hsts_directives() {
        for value in [
            "max-age=60; includeSubDomains",
            " ; InClUdEsUbDoMaInS ; MAX-AGE = \"6\\0\" ; ",
            "ext=\"a;b\\\"c\"; includeSubDomains; max-age=60",
            "ext=\"\"; includeSubDomains; max-age=60",
        ] {
            assert_eq!(
                parse_policy(value.as_bytes()),
                Some((Duration::from_secs(60), true))
            );
        }
        for value in [
            "includeSubDomains",
            "max-age=+60",
            "max-age=\"\"",
            "max-age=18446744073709551616",
            "max-age=60; max-age=0",
            "max-age=60; includeSubDomains=1",
            "max-age=60; includeSubDomains; IncludeSubDomains",
            "max-age=60; ext; EXT",
            "max-age=60; invalid directive",
            "max-age=60; ext=\"unterminated",
            "max-age=60; ext=\"closed\"junk",
            "max-age=60; ext=;",
            "max-age=60; =value",
            "max-age=60, max-age=0",
        ] {
            assert_eq!(parse_policy(value.as_bytes()), None, "{value}");
        }
        assert_eq!(
            parse_policy(b"max-age=18446744073709551615"),
            Some((Duration::from_secs(u64::MAX), false))
        );
        assert_eq!(
            parse_policy(b"ext=\"\xff\"; max-age=60"),
            Some((Duration::from_secs(60), false))
        );
    }

    #[test]
    fn ignores_policies_from_http_and_ip_addresses() {
        let hsts = Hsts::default();
        for uri in ["http://example.com", "https://127.0.0.1", "https://[::1]"] {
            learn(&hsts, uri, &["max-age=60"]);
        }
        assert!(hsts.policies.lock().unwrap().is_empty());
    }

    #[test]
    fn learns_and_removes_only_the_origin_hosts_policy() {
        let hsts = Hsts::default();
        let child = "https://child.example.com";
        learn(
            &hsts,
            "https://Example.COM.:8443",
            &["max-age=60; includeSubDomains"],
        );
        learn(&hsts, child, &["max-age=60"]);
        assert!(hsts.applies_to("exAmPle.COM"));
        assert!(hsts.applies_to("deep.child.example.com"));
        assert!(!hsts.applies_to("notexample.com"));
        learn(&hsts, "http://example.com", &["max-age=0"]);
        assert!(hsts.applies_to("example.com"));
        learn(&hsts, child, &["max-age=0"]);
        assert!(hsts.applies_to("child.example.com"));
        learn(&hsts, child, &["max-age=60"]);
        learn(&hsts, "https://example.com", &["max-age=0"]);
        assert!(!hsts.applies_to("example.com"));
        assert!(hsts.applies_to("child.example.com"));
        assert!(!hsts.applies_to("deep.child.example.com"));
    }

    #[test]
    fn evicts_expired_policies() {
        let mut hsts = Hsts::default();
        hsts.policies.get_mut().unwrap().insert(
            "example.com".into(),
            Policy {
                learned_at: Instant::now(),
                max_age: Duration::ZERO,
                include_subdomains: true,
            },
        );
        assert!(!hsts.applies_to("example.com"));
        assert!(hsts.policies.lock().unwrap().is_empty());
    }

    #[test]
    fn uses_only_the_first_header_field() {
        let hsts = Hsts::default();
        let uri = "https://example.com";
        learn(&hsts, uri, &["invalid", "max-age=60"]);
        assert!(!hsts.applies_to("example.com"));
        learn(&hsts, uri, &["max-age=60", "max-age=0"]);
        assert!(hsts.applies_to("example.com"));
    }

    #[test]
    fn upgrades_uris_and_maps_only_explicit_port_80() -> Result<()> {
        let hsts = Hsts::default();
        learn(
            &hsts,
            "https://example.com",
            &["max-age=60; includeSubDomains"],
        );
        for (original, expected) in [
            (
                "http://example.com/a%2Fb?x=y",
                "https://example.com/a%2Fb?x=y",
            ),
            ("http://example.com:80/", "https://example.com:443/"),
            (
                "http://sub.example.com:8080/",
                "https://sub.example.com:8080/",
            ),
            ("http://notexample.com/", "http://notexample.com/"),
            ("https://example.com:80/", "https://example.com:80/"),
        ] {
            assert_eq!(hsts.upgrade(original.parse().unwrap())?, expected);
        }
        Ok(())
    }
}
