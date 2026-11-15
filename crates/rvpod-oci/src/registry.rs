//! A client for the OCI distribution API (Docker's "registry v2"), with
//! anonymous bearer-token authentication.
//!
//! A registry answers an unauthenticated request with `401` and a
//! `WWW-Authenticate: Bearer realm=...,service=...,scope=...` header. The
//! client asks the realm (a token service) for a pull token for that scope,
//! with no credentials, and repeats the request with it. Blobs are often
//! served from a CDN by redirect; the token is not sent there (the HTTP
//! client drops `Authorization` on a redirect).
//!
//! Nothing the registry sends is trusted here: the callers hash manifests and
//! blobs against their digests. Private images, which need credentials, are
//! not supported.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use ureq::http::StatusCode;

use crate::error::{Error, Result};
use crate::manifest::ACCEPT_MANIFESTS;
use crate::pull::{MANIFEST_LIMIT, RawManifest, Source};
use crate::reference::{Digest, Reference};

/// A registry reached over HTTPS (or plain HTTP, for a loopback address
/// (see [`is_loopback`]), which is how tests and local registries are
/// reached).
#[derive(Debug)]
pub struct Registry {
    agent: ureq::Agent,
    base: String,
    /// The token last issued, with the scope it is for.
    token: RefCell<Option<(String, String)>>,
}

/// The parameters of a `Bearer` challenge.
#[derive(Debug, PartialEq, Eq)]
struct Challenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

/// Whether `host` (a hostname or address with an optional `:port`, as in a
/// URL's authority) is exactly `localhost`, `127.0.0.1` or `[::1]`. Not a
/// prefix: `localhost.evil.example` is somebody else's.
fn is_loopback(host: &str) -> bool {
    // The name, and what follows it (nothing, or `:port`).
    let (name, rest) = if let Some(inner) = host.strip_prefix('[') {
        match inner.split_once(']') {
            Some((addr, rest)) => (format!("[{addr}]"), rest),
            None => return false,
        }
    } else {
        let end = host.find(':').unwrap_or(host.len());
        (host[..end].to_owned(), &host[end..])
    };
    let port_ok = rest.is_empty()
        || rest
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    port_ok && matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

/// Refuses a token service that is not reached over HTTPS, unless it is a
/// loopback address: the realm is the registry's word, and a plain-HTTP
/// one would let anyone on the path read or swap the token.
fn check_realm(realm: &str) -> Result<()> {
    let refuse = |why: &str| {
        Err(Error::Registry(format!(
            "the registry's token service {realm} is refused: {why}"
        )))
    };
    if realm.starts_with("https://") {
        return Ok(());
    }
    match realm.strip_prefix("http://") {
        Some(rest) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            // Userinfo (`user@host`) would hide the real host from a prefix check.
            if !authority.contains('@') && is_loopback(authority) {
                Ok(())
            } else {
                refuse("it is not HTTPS (only a loopback address may use plain HTTP)")
            }
        }
        None => refuse("it is not an http or https URL"),
    }
}

impl Registry {
    /// A client for the registry `image` is in.
    #[must_use]
    pub fn new(image: &Reference) -> Self {
        let host = image.api_host();
        let local = is_loopback(host);
        let config = ureq::Agent::config_builder()
            // 401 is an answer to act on, not an error.
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::Rustls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .user_agent(concat!("rvpod-oci/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_mins(1)))
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            base: format!("{}://{host}", if local { "http" } else { "https" }),
            token: RefCell::new(None),
        }
    }

    /// Sends a GET, answering a bearer challenge once, and returns the
    /// response if it succeeded.
    fn get(
        &self,
        url: &str,
        accept: Option<&str>,
        repository: &str,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        self.request(false, url, accept, repository)
    }

    /// [`Self::get`], or a HEAD if `head`.
    fn request(
        &self,
        head: bool,
        url: &str,
        accept: Option<&str>,
        repository: &str,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let method = if head { "HEAD" } else { "GET" };
        let send = |token: Option<&str>| {
            let mut request = if head {
                self.agent.head(url)
            } else {
                self.agent.get(url)
            };
            if let Some(accept) = accept {
                request = request.header("Accept", accept);
            }
            if let Some(token) = token {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            request
                .call()
                .map_err(|e| Error::Http(format!("{method} {url}: {e}")))
        };
        let cached = self.token.borrow().as_ref().map(|(_, t)| t.clone());
        let mut response = send(cached.as_deref())?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let challenge = response
                .headers()
                .get_all("www-authenticate")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find_map(parse_challenge)
                .ok_or_else(|| {
                    Error::Http(format!(
                        "{method} {url}: the registry wants credentials, and rvpod only pulls anonymously"
                    ))
                })?;
            let token = self.fetch_token(&challenge, repository)?;
            response = send(Some(&token))?;
            *self.token.borrow_mut() = Some((challenge.scope.unwrap_or_default(), token));
        }
        match response.status() {
            s if s.is_success() => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Error::Http(format!(
                "{method} {url}: access denied; the image may be private, which rvpod cannot pull"
            ))),
            StatusCode::NOT_FOUND => Err(Error::Http(format!("{method} {url}: not found"))),
            StatusCode::TOO_MANY_REQUESTS => Err(Error::Http(format!(
                "{method} {url}: the registry is rate limiting this address; try again later"
            ))),
            s => Err(Error::Http(format!(
                "{method} {url}: the registry answered {s}"
            ))),
        }
    }

    /// The digest the registry gives the manifest or index `image` names, from
    /// a HEAD request: Docker Hub counts only GETs of manifests against its
    /// pull limits, so this is how to ask whether an image has changed. It
    /// is the registry's word and nothing is verified: use it to name a
    /// cache, never to trust content (the build checks every digest itself).
    pub fn top_digest(&self, image: &Reference) -> Result<Digest> {
        let url = format!(
            "{}/v2/{}/manifests/{}",
            self.base,
            image.repository,
            image.manifest_reference()
        );
        let response = self.request(true, &url, Some(ACCEPT_MANIFESTS), &image.repository)?;
        let header = response
            .headers()
            .get("docker-content-digest")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                Error::Registry(format!(
                    "HEAD {url}: the registry sent no Docker-Content-Digest"
                ))
            })?;
        Digest::parse(header)
    }

    /// Asks the challenge's token service for an anonymous pull token.
    fn fetch_token(&self, challenge: &Challenge, repository: &str) -> Result<String> {
        check_realm(&challenge.realm)?;
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let scope = challenge
            .scope
            .clone()
            .unwrap_or_else(|| format!("repository:{repository}:pull"));
        let mut url = format!("{}?scope={}", challenge.realm, percent_encode(&scope));
        if let Some(service) = &challenge.service {
            let _ = write!(url, "&service={}", percent_encode(service));
        }
        let mut response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| Error::Http(format!("GET {url}: {e}")))?;
        if !response.status().is_success() {
            return Err(Error::Http(format!(
                "GET {url}: the token service answered {}",
                response.status()
            )));
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(1 << 20)
            .read_to_vec()
            .map_err(|e| Error::Http(format!("GET {url}: {e}")))?;
        let token: Token = serde_json::from_slice(&body).map_err(|e| {
            Error::Registry(format!("the token service's answer is not valid: {e}"))
        })?;
        token
            .token
            .or(token.access_token)
            .ok_or_else(|| Error::Registry("the token service sent no token".to_owned()))
    }
}

impl Source for Registry {
    fn manifest(&self, image: &Reference, reference: &str) -> Result<RawManifest> {
        let url = format!(
            "{}/v2/{}/manifests/{reference}",
            self.base, image.repository
        );
        let mut response = self.get(&url, Some(ACCEPT_MANIFESTS), &image.repository)?;
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = response
            .body_mut()
            .with_config()
            .limit(MANIFEST_LIMIT)
            .read_to_vec()
            .map_err(|e| Error::Http(format!("GET {url}: {e}")))?;
        Ok(RawManifest { body, content_type })
    }

    fn blob(&self, image: &Reference, digest: &Digest) -> Result<Box<dyn Read>> {
        let url = format!("{}/v2/{}/blobs/{digest}", self.base, image.repository);
        let response = self.get(&url, None, &image.repository)?;
        Ok(Box::new(response.into_body().into_reader()))
    }
}

/// Reads a `Bearer` challenge: `Bearer realm="...",service="...",scope="..."`
/// (values may be quoted, and a quoted scope may hold commas).
fn parse_challenge(header: &str) -> Option<Challenge> {
    let rest = header
        .trim()
        .strip_prefix("Bearer")
        .or_else(|| header.trim().strip_prefix("bearer"))?;
    let (mut realm, mut service, mut scope) = (None, None, None);
    let mut chars = rest.trim_start().chars().peekable();
    loop {
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' {
                break;
            }
            key.push(c);
            chars.next();
        }
        chars.next()?; // the `=`
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => value.extend(chars.next()),
                    '"' => break,
                    c => value.push(c),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                value.push(c);
                chars.next();
            }
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "realm" => realm = Some(value),
            "service" => service = Some(value),
            "scope" => scope = Some(value),
            _ => {}
        }
        // Skip the comma and any space after it.
        while chars.peek().is_some_and(|c| *c == ',' || c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
    }
    Some(Challenge {
        realm: realm?,
        service,
        scope,
    })
}

/// Percent-encodes a query value.
fn percent_encode(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn parses_docker_hubs_and_ghcrs_challenges() {
        let hub = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/python:pull""#;
        assert_eq!(
            parse_challenge(hub).unwrap(),
            Challenge {
                realm: "https://auth.docker.io/token".into(),
                service: Some("registry.docker.io".into()),
                scope: Some("repository:library/python:pull".into()),
            }
        );
        let ghcr = r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:o/n:pull,push""#;
        assert_eq!(
            parse_challenge(ghcr).unwrap().scope.as_deref(),
            Some("repository:o/n:pull,push")
        );
        let bare = parse_challenge("Bearer realm=https://t.example/token").unwrap();
        assert_eq!(
            (bare.realm.as_str(), bare.service),
            ("https://t.example/token", None)
        );
        assert!(parse_challenge(r#"Basic realm="registry""#).is_none());
        assert_eq!(
            percent_encode("repository:a/b:pull"),
            "repository%3Aa%2Fb%3Apull"
        );
    }

    /// A registry on localhost that wants a token for everything under /v2/
    /// and has one manifest and one blob: the whole bearer flow (five
    /// requests, the last a HEAD), without the network.
    #[test]
    fn follows_the_bearer_challenge_and_reads_a_manifest_and_a_blob() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let mut seen = Vec::new();
            // One connection per request: `Connection: close` on everything.
            for stream in listener.incoming().take(5) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut authorized = false;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    authorized |= line
                        .to_ascii_lowercase()
                        .starts_with("authorization: bearer sesame");
                }
                let path = request_line.split(' ').nth(1).unwrap().to_owned();
                let head = request_line.starts_with("HEAD ");
                seen.push(format!(
                    "{}{path} {authorized}",
                    if head { "HEAD " } else { "" }
                ));
                let (status, headers, body) = if path.starts_with("/token") {
                    ("200 OK", String::new(), r#"{"token": "sesame"}"#.to_owned())
                } else if !authorized {
                    (
                        "401 Unauthorized",
                        format!(
                            "WWW-Authenticate: Bearer realm=\"http://127.0.0.1:{port}/token\",service=\"test\",scope=\"repository:app:pull\"\r\n"
                        ),
                        String::new(),
                    )
                } else if path.contains("/manifests/") {
                    (
                        "200 OK",
                        format!(
                            "Content-Type: application/vnd.oci.image.manifest.v1+json\r\nDocker-Content-Digest: {}\r\n",
                            Digest::of(b"{\"manifest\": true}")
                        ),
                        "{\"manifest\": true}".to_owned(),
                    )
                } else {
                    ("200 OK", String::new(), "blob bytes".to_owned())
                };
                // A HEAD response has the headers of the GET and no body.
                let sent = if head { "" } else { &body };
                write!(stream, "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{sent}", body.len()).unwrap();
            }
            seen
        });

        let image = Reference::parse(&format!("localhost:{port}/app:latest")).unwrap();
        let registry = Registry::new(&image);
        let manifest = registry.manifest(&image, "latest").unwrap();
        assert_eq!(manifest.body, b"{\"manifest\": true}");
        assert_eq!(
            manifest.content_type.as_deref(),
            Some("application/vnd.oci.image.manifest.v1+json")
        );
        // The token is kept: the blob request carries it first time.
        let digest = Digest::of(b"blob bytes");
        let mut blob = String::new();
        registry
            .blob(&image, &digest)
            .unwrap()
            .read_to_string(&mut blob)
            .unwrap();
        assert_eq!(blob, "blob bytes");
        // What a tag names now, by HEAD, with no body.
        assert_eq!(
            registry.top_digest(&image).unwrap(),
            Digest::of(b"{\"manifest\": true}")
        );
        let seen = server.join().unwrap();
        assert_eq!(seen[0], "/v2/app/manifests/latest false");
        assert!(
            seen[1].starts_with("/token?scope=repository%3Aapp%3Apull&service=test"),
            "{seen:?}"
        );
        assert_eq!(seen[2], "/v2/app/manifests/latest true");
        assert_eq!(seen[3], format!("/v2/app/blobs/{digest} true"));
        assert_eq!(seen[4], "HEAD /v2/app/manifests/latest true");
    }

    #[test]
    fn only_loopback_hosts_get_plain_http() {
        for yes in [
            "localhost",
            "localhost:5000",
            "127.0.0.1",
            "127.0.0.1:8080",
            "[::1]",
            "[::1]:5000",
        ] {
            assert!(is_loopback(yes), "{yes}");
        }
        for no in [
            "localhost.evil.example",
            "localhost.evil.example:5000",
            "localhostx",
            "127.0.0.1.nip.io",
            "127.0.0.10",
            "127.0.0.1:",
            "127.0.0.1:80a",
            "[::2]",
            "[::1",
            "[::1]x",
            "::1",
            "ghcr.io",
            "registry-1.docker.io",
            "",
        ] {
            assert!(!is_loopback(no), "{no}");
        }
        // The registry's own scheme follows.
        let local = Registry::new(&Reference::parse("localhost:5000/a:b").unwrap());
        assert!(local.base.starts_with("http://"));
        let evil = Registry::new(&Reference::parse("localhost.evil.example/a:b").unwrap());
        assert!(evil.base.starts_with("https://"));
        let hub = Registry::new(&Reference::parse("alpine").unwrap());
        assert!(hub.base.starts_with("https://"));
    }

    #[test]
    fn a_token_service_must_use_https_unless_it_is_loopback() {
        for ok in [
            "https://auth.docker.io/token",
            "http://localhost:5000/token",
            "http://127.0.0.1/token",
            "http://[::1]:9000/token?x=1",
        ] {
            check_realm(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "http://auth.docker.io/token",
            "http://localhost.evil.example/token",
            "http://localhost@evil.example/token",
            "http://evil.example/localhost",
            "ftp://localhost/token",
            "//auth.docker.io/token",
            "auth.docker.io/token",
        ] {
            assert!(check_realm(bad).is_err(), "{bad}");
        }
    }
}
