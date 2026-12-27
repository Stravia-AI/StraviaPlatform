use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;

use axum::{Json, response::IntoResponse};
pub(crate) use stravia_api_contract::RequestOrigin;
use stravia_api_contract::{AdminOriginContext, ErrorEnvelope, RequestProvenance, RequestSource};

/// Immutable, validated deployment policy for the entire Server management surface.
#[derive(Clone, Default)]
pub struct AdminEntryPolicy(Arc<Policy>);

#[derive(Default)]
struct Policy {
    origins: Vec<RequestOrigin>,
    proxies: Vec<IpNetwork>,
}

impl AdminEntryPolicy {
    pub fn new(origins: &[String], proxies: &[String]) -> anyhow::Result<Self> {
        let origins = origins
            .iter()
            .map(|value| RequestOrigin::parse(value.trim()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let proxies = proxies
            .iter()
            .map(|value| IpNetwork::parse(value.trim()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self(Arc::new(Policy { origins, proxies })))
    }

    pub fn allows_http(&self) -> bool {
        self.0.origins.is_empty() || self.0.origins.iter().any(|origin| !origin.is_secure())
    }

    pub fn unrestricted(&self) -> bool {
        self.0.origins.is_empty()
    }

    pub(crate) fn protect(&self, app: Router) -> Router {
        app.layer(middleware::from_fn_with_state(self.clone(), require_entry))
    }

    fn recover(&self, request: &Request) -> anyhow::Result<RequestProvenance> {
        let peer_ip = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0.ip().to_canonical());
        let trusted = peer_ip.is_some_and(|ip| self.0.proxies.iter().any(|net| net.contains(ip)));
        let headers = request.headers();
        let direct = || -> anyhow::Result<_> {
            Ok((
                "http",
                single_header(headers, "host")?.context("Host required")?,
            ))
        };
        let ((scheme, authority), source) = if trusted {
            if headers.contains_key("forwarded") {
                bail!("Forwarded is not supported");
            }
            let proto = single_header(headers, "x-forwarded-proto")?;
            let host = single_header(headers, "x-forwarded-host")?;
            let pair = match (proto, host) {
                (Some(proto @ ("http" | "https")), Some(host)) => (proto, host),
                (None, None) => direct()?,
                _ => bail!("forwarding metadata must contain one protocol and authority pair"),
            };
            // Ambiguous XFF cannot identify a client, but must not downgrade a valid HTTPS origin.
            let client_ip = match single_header(headers, "x-forwarded-for") {
                Ok(Some(ip)) => ip.parse::<IpAddr>().ok().map(|ip| ip.to_canonical()),
                Ok(None) | Err(_) => None,
            };
            (
                pair,
                RequestSource::TrustedProxy {
                    forwarded_origin: proto.is_some(),
                    client_ip,
                },
            )
        } else {
            let ignored = [
                "forwarded",
                "x-forwarded-proto",
                "x-forwarded-host",
                "x-forwarded-for",
            ]
            .iter()
            .any(|name| headers.contains_key(*name));
            (
                direct()?,
                if ignored {
                    RequestSource::UntrustedForwarding
                } else {
                    RequestSource::Direct
                },
            )
        };
        if authority.contains(['/', '?', '#', '@']) {
            bail!("request authority must contain only host and optional port");
        }
        let origin = RequestOrigin::parse(&format!("{scheme}://{authority}"))?;
        // An absolute-form request target cannot contradict the transport Host.
        if let Some(uri_authority) = request.uri().authority() {
            let uri_scheme = request.uri().scheme_str().unwrap_or("http");
            let direct_host = single_header(headers, "host")?.context("Host required")?;
            if direct_host.contains('/')
                || RequestOrigin::parse(&format!("{uri_scheme}://{uri_authority}"))?
                    != RequestOrigin::parse(&format!("http://{direct_host}"))?
            {
                bail!("request target conflicts with Host");
            }
        }
        if !self.0.origins.is_empty() && !self.0.origins.contains(&origin) {
            bail!("management entry is not allowed");
        }
        Ok(RequestProvenance {
            origin,
            peer_ip,
            source,
        })
    }
}

async fn require_entry(
    State(policy): State<AdminEntryPolicy>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    // These namespaces belong to independent protocol authentication, not management.
    if crate::is_gateway_namespace(path)
        || matches!(path, "/healthz" | "/readyz" | "/worker")
        || path.starts_with("/worker/")
    {
        return next.run(request).await;
    }
    match policy.recover(&request) {
        Ok(provenance) => {
            let extensions = request.extensions_mut();
            extensions.insert(AdminOriginContext::Server(provenance.origin.clone()));
            extensions.insert(provenance.origin.clone());
            extensions.insert(provenance);
            next.run(request).await
        }
        Err(_) => (
            StatusCode::FORBIDDEN,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(ErrorEnvelope::new(
                "admin_entry_forbidden",
                "This management entry is not allowed.",
            )),
        )
            .into_response(),
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> anyhow::Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let value = value.to_str().context("invalid origin metadata")?;
    if values.next().is_some() || value.is_empty() || value.contains(',') {
        bail!("ambiguous origin metadata");
    }
    Ok(Some(value))
}

struct IpNetwork {
    address: IpAddr,
    prefix: u8,
}

impl IpNetwork {
    fn parse(value: &str) -> anyhow::Result<Self> {
        let (address, prefix) = match value.split_once('/') {
            Some((address, prefix)) => (
                address,
                Some(
                    prefix
                        .parse::<u8>()
                        .context("invalid trusted proxy prefix")?,
                ),
            ),
            None => (value, None),
        };
        let address: IpAddr = address
            .parse()
            .context("trusted proxy must be an IP address or CIDR")?;
        let bits = if address.is_ipv4() { 32 } else { 128 };
        let mut prefix = prefix.unwrap_or(bits);
        if prefix > bits {
            bail!("trusted proxy prefix exceeds address width");
        }
        let address = if let IpAddr::V6(ip) = address {
            if let Some(ip) = ip.to_ipv4_mapped() {
                if prefix < 96 {
                    bail!("mapped IPv4 proxy prefix must be at least 96");
                }
                prefix -= 96;
                IpAddr::V4(ip)
            } else {
                address
            }
        } else {
            address
        };
        Ok(Self { address, prefix })
    }

    fn contains(&self, peer: IpAddr) -> bool {
        match (self.address, peer) {
            (IpAddr::V4(network), IpAddr::V4(peer)) => {
                let mask = u32::MAX
                    .checked_shl(u32::from(32 - self.prefix))
                    .unwrap_or(0);
                u32::from(network) & mask == u32::from(peer) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(peer)) => {
                let mask = u128::MAX
                    .checked_shl(u32::from(128 - self.prefix))
                    .unwrap_or(0);
                u128::from(network) & mask == u128::from(peer) & mask
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Extension, body::Body, routing::get};
    use tower::ServiceExt;

    fn request(peer: &str) -> Request {
        Request::builder()
            .header("host", "backend.test:8080")
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn untrusted_claims_never_establish_loopback_or_https() {
        let policy = AdminEntryPolicy::new(&[], &["10.0.0.0/8".into()]).unwrap();
        let mut req = request("192.0.2.1:3000");
        assert_eq!(policy.recover(&req).unwrap().source, RequestSource::Direct);
        for (key, value) in [
            ("x-forwarded-for", "127.0.0.1"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "localhost"),
            ("forwarded", "for=127.0.0.1;proto=https;host=localhost"),
        ] {
            req.headers_mut().insert(key, value.parse().unwrap());
            let facts = policy.recover(&req).unwrap();
            assert_eq!(facts.source, RequestSource::UntrustedForwarding);
            assert_eq!(facts.client_ip(), Some("192.0.2.1".parse().unwrap()));
            assert_eq!(facts.origin.as_str(), "http://backend.test:8080");
            req.headers_mut().remove(key);
        }
        req.extensions_mut().clear();
        req.headers_mut()
            .insert("x-forwarded-for", "::1".parse().unwrap());
        let facts = policy.recover(&req).unwrap();
        assert_eq!(facts.source, RequestSource::UntrustedForwarding);
        assert_eq!(facts.client_ip(), None);
    }

    #[tokio::test]
    async fn trusted_proxy_delivers_consistent_extensions() {
        let policy = AdminEntryPolicy::new(
            &["https://admin.test".into()],
            &["::ffff:10.0.0.0/104".into()],
        )
        .unwrap();
        let app = policy.protect(Router::new().route(
            "/",
            get(
                |Extension(facts): Extension<RequestProvenance>,
                 Extension(origin): Extension<RequestOrigin>,
                 Extension(context): Extension<AdminOriginContext>| async move {
                    assert_eq!(facts.origin, origin);
                    assert!(context.allows_origin_header(Some("https://admin.test")));
                    assert_eq!(origin.as_str(), "https://admin.test");
                    assert_eq!(facts.peer_ip, Some("10.0.0.1".parse().unwrap()));
                    assert!(matches!(
                        facts.source,
                        RequestSource::TrustedProxy {
                            forwarded_origin: true,
                            ..
                        }
                    ));
                    assert_eq!(facts.client_ip(), Some("192.0.2.1".parse().unwrap()));
                },
            ),
        ));
        for (peer, expected) in [
            ("[::ffff:10.0.0.1]:3000", StatusCode::OK),
            ("192.0.2.2:3000", StatusCode::FORBIDDEN),
        ] {
            let mut req = request(peer);
            for (key, value) in [
                ("x-forwarded-host", "ADMIN.test:443"),
                ("x-forwarded-proto", "https"),
                ("x-forwarded-for", "::ffff:192.0.2.1"),
            ] {
                req.headers_mut().insert(key, value.parse().unwrap());
            }
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
        }
    }

    #[test]
    fn ambiguous_client_is_unknown_and_ambiguous_origin_rejected() {
        let policy = AdminEntryPolicy::new(&[], &["127.0.0.1".into()]).unwrap();
        let mut req = request("127.0.0.1:3000");
        assert_eq!(policy.recover(&req).unwrap().client_ip(), None);
        let xff = "x-forwarded-for";
        for value in ["invalid", "127.0.0.1, 192.0.2.2"] {
            req.headers_mut().insert(xff, value.parse().unwrap());
            assert_eq!(policy.recover(&req).unwrap().client_ip(), None);
        }
        req.headers_mut().insert(xff, "127.0.0.1".parse().unwrap());
        req.headers_mut().append(xff, "192.0.2.2".parse().unwrap());
        assert_eq!(policy.recover(&req).unwrap().client_ip(), None);
        req.headers_mut()
            .insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(policy.recover(&req).is_err());
        req.headers_mut()
            .insert("x-forwarded-host", "admin.test".parse().unwrap());
        assert!(policy.recover(&req).unwrap().origin.is_secure());
        req.headers_mut()
            .insert("forwarded", "proto=http".parse().unwrap());
        assert!(policy.recover(&req).is_err());
    }
}
