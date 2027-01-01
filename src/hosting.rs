//! Listener addresses and browser origins are independent. Only a known
//! reverse proxy can supply requests for the configured HTTPS authorities.
use crate::prelude::*;
use ipnet::IpNet;
use std::{
    env,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};

pub struct Config {
    pub listen: SocketAddr,
    pub hosted: Option<Arc<Hosted>>,
    pub origin: Option<String>,
    pub agent_privileges: AgentPrivileges,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentPrivileges {
    #[default]
    Standard,
    Extended,
}

impl AgentPrivileges {
    fn parse(value: Option<&str>) -> Result<Self> {
        match value {
            None | Some("standard") => Ok(Self::Standard),
            Some("extended") => Ok(Self::Extended),
            _ => bail!("Set LUMI_AGENT_PRIVILEGES to standard or extended."),
        }
    }
}

pub struct Hosted {
    pub studio: String,
    pub apps: String,
    proxies: Vec<IpNet>,
}

pub(crate) fn dns_name(host: &str) -> bool {
    host.contains('.')
        && hostname_validator::is_valid(host)
        && !host.bytes().any(|b| b.is_ascii_uppercase())
        && host.parse::<std::net::IpAddr>().is_err()
}

impl Config {
    pub fn load(port: Option<u16>) -> Result<Self> {
        let get = |key| {
            env::var_os(key)
                .map(|s| {
                    s.into_string()
                        .map_err(|_| anyhow::anyhow!("Invalid {key}"))
                })
                .transpose()
        };
        let mut config = Self::parse(
            port,
            get("LUMI_BIND")?,
            get("LUMI_PUBLIC_URL")?,
            get("LUMI_APP_DOMAIN")?,
            get("LUMI_TRUSTED_PROXIES")?,
        )?;
        config.agent_privileges = AgentPrivileges::parse(get("LUMI_AGENT_PRIVILEGES")?.as_deref())?;
        ensure!(
            cfg!(feature = "microvm") || config.agent_privileges == AgentPrivileges::Standard,
            "Extended agent privileges require the microvm feature."
        );
        if config.hosted.is_some() {
            ensure!(
                cfg!(feature = "microvm"),
                "Hosted mode requires the microvm feature."
            );
            for key in [
                "LUMI_OIDC_CLIENT_ID",
                "LUMI_OIDC_ISSUER",
                "LUMI_OIDC_CLIENT_SECRET_FILE",
            ] {
                ensure!(
                    get(key)?.is_some_and(|v| !v.trim().is_empty()),
                    "Set {key} to serve Lumi over HTTPS."
                );
            }
        }
        Ok(config)
    }

    pub(crate) fn parse(
        port: Option<u16>,
        bind: Option<String>,
        origin: Option<String>,
        apps: Option<String>,
        proxies: Option<String>,
    ) -> Result<Self> {
        ensure!(
            bind.is_none() || port.is_none(),
            "Use either LUMI_BIND or --port."
        );
        let listen = match bind {
            Some(addr) => addr
                .parse::<SocketAddr>()
                .context("LUMI_BIND requires an IP address and port.")?,
            None => SocketAddr::from((Ipv4Addr::LOCALHOST, port.unwrap_or(7842))),
        };
        let origin = origin.map(|s| s.strip_suffix('/').unwrap_or(&s).to_owned());
        if listen.ip() == Ipv4Addr::LOCALHOST
            && apps.is_none()
            && proxies.is_none()
            && !origin.as_deref().is_some_and(|s| s.starts_with("https://"))
        {
            if let Some(url) = &origin {
                let uri: axum::http::Uri = url.parse().context("Invalid LUMI_PUBLIC_URL")?;
                ensure!(
                    uri.port_u16().is_some_and(|p| p > 0
                        && (*url == format!("http://127.0.0.1:{p}")
                            || *url == format!("http://localhost:{p}"))),
                    "LUMI_PUBLIC_URL must be a loopback URL with a port or an HTTPS studio origin."
                );
            }
            return Ok(Self {
                listen,
                origin,
                agent_privileges: AgentPrivileges::default(),
                hosted: None,
            });
        }
        ensure!(
            listen.port() != 0,
            "Set a fixed LUMI_BIND port for hosted access."
        );
        let studio = origin
            .as_deref()
            .and_then(|s| s.strip_prefix("https://"))
            .filter(|s| dns_name(s))
            .context("Set LUMI_PUBLIC_URL to the HTTPS studio origin.")?
            .to_owned();
        let apps = apps
            .filter(|s| dns_name(s) && s.len() <= 200)
            .context("Set LUMI_APP_DOMAIN to the DNS suffix without a wildcard.")?;
        ensure!(
            studio != apps
                && !studio.ends_with(&format!(".{apps}"))
                && !apps.ends_with(&format!(".{studio}")),
            "Keep LUMI_APP_DOMAIN separate from the studio hostname."
        );
        let proxies = proxies
            .context("Set LUMI_TRUSTED_PROXIES to the proxy peers.")?
            .split(',')
            .map(|peer| {
                let peer = peer.trim();
                let network = peer
                    .parse::<IpNet>()
                    .or_else(|_| peer.parse::<std::net::IpAddr>().map(IpNet::from))
                    .context("Invalid LUMI_TRUSTED_PROXIES address or network.")?;
                ensure!(
                    network.prefix_len() > 0 && !network.addr().is_unspecified(),
                    "Specify trusted proxy peers, not all addresses."
                );
                Ok(network)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            listen,
            origin,
            agent_privileges: AgentPrivileges::default(),
            hosted: Some(Arc::new(Hosted {
                studio,
                apps,
                proxies,
            })),
        })
    }
}

impl Hosted {
    pub fn log_routes(&self) {
        tracing::info!(
            studio = %self.studio,
            app_domain = %self.apps,
            trusted_proxy_networks = self.proxies.len(),
            "Serving HTTPS origins behind a reverse proxy"
        );
    }

    #[cfg(feature = "microvm")]
    pub fn accepts(&self, req: &axum::extract::Request, authority: &str) -> bool {
        use axum::{extract::ConnectInfo, http::header};
        let h = req.headers();
        let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
            return false;
        };
        self.proxies.iter().any(|p| p.contains(&peer.ip()))
            && h.get("x-forwarded-proto").is_some_and(|s| s == "https")
            && h.get("x-forwarded-host").is_none_or(|s| s == authority)
            && [
                header::ORIGIN.as_str(),
                "x-forwarded-host",
                "x-forwarded-proto",
                "sec-fetch-site",
                "sec-fetch-dest",
                "sec-fetch-mode",
                "x-forwarded-for",
                "referer",
            ]
            .iter()
            .all(|key| h.get_all(*key).iter().count() <= 1)
            && !h.contains_key("forwarded")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_extended_enables_system_packages() {
        use AgentPrivileges::*;
        assert_eq!(AgentPrivileges::parse(None).unwrap(), Standard);
        assert_eq!(AgentPrivileges::parse(Some("standard")).unwrap(), Standard);
        assert_eq!(AgentPrivileges::parse(Some("extended")).unwrap(), Extended);
        for invalid in ["", "admin", "true", "Extended", "extended "] {
            assert!(AgentPrivileges::parse(Some(invalid)).is_err());
        }
    }
    #[cfg(feature = "microvm")]
    #[test]
    fn require_the_actual_proxy_peer_and_unambiguous_headers() {
        use axum::{
            body::Body,
            extract::ConnectInfo,
            http::{HeaderValue, Request},
        };
        let config = Config::parse(
            Some(7842),
            None,
            Some("https://studio.test".into()),
            Some("apps.test".into()),
            Some("10.0.0.1".into()),
        )
        .unwrap();
        let site = config.hosted.unwrap();
        let mut req = Request::builder()
            .header("host", "studio.test")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        let accepts = |r: &Request<Body>| site.accepts(r, "studio.test");
        assert!(!accepts(&req));
        for (address, accepted) in [("10.0.0.2:9000", false), ("10.0.0.1:9000", true)] {
            req.extensions_mut()
                .insert(ConnectInfo(address.parse::<SocketAddr>().unwrap()));
            assert_eq!(accepts(&req), accepted);
        }
        for (name, value) in [
            ("x-forwarded-host", "other.test"),
            ("forwarded", "host=other.test"),
            ("x-forwarded-proto", "http"),
        ] {
            let before = req.headers().clone();
            req.headers_mut()
                .append(name, HeaderValue::from_static(value));
            assert!(!accepts(&req));
            *req.headers_mut() = before;
        }
    }

    #[test]
    fn local_or_complete_hosted_configuration() {
        let parse = |url: &str, suffix: &str, peers: &str| {
            Config::parse(
                None,
                Some("192.0.2.1:7842".into()),
                Some(url.into()),
                Some(suffix.into()),
                Some(peers.into()),
            )
        };
        let url = "https://studio.example.org";
        let apps = "apps.example.org";
        let peers = "192.0.2.4,2001:db8::/64";
        assert!(parse(url, apps, peers).is_ok());
        for bad in [
            "http://localhost:7842",
            "https://a@studio.example.org",
            "https://test.org?foo",
            "https://test.org/#",
            "https://test.org:8443",
            "https://*.example.org",
            "https://a.apps.example.org",
        ] {
            assert!(parse(bad, apps, peers).is_err(), "{bad}");
        }
        for bad in [
            "*.test.org",
            "example.org",
            "studio.example.org",
            "x..test.org",
        ] {
            assert!(parse(url, bad, peers).is_err());
        }
        for bad in ["", "0.0.0.0/0", "::/0", "*"] {
            assert!(parse(url, apps, bad).is_err());
        }
        assert!(
            Config::parse(Some(0), None, None, None, None)
                .unwrap()
                .hosted
                .is_none()
        );
        assert!(Config::parse(None, Some("0.0.0.0:7842".into()), None, None, None).is_err());
        assert!(
            Config::parse(Some(7842), Some("127.0.0.1:7842".into()), None, None, None).is_err()
        );
    }
}
