use async_trait::async_trait;
use eyre::{eyre, Result};
use lazy_static::lazy_static;
use reqwest::dns::Addrs;
use reqwest::{dns::Resolve, redirect::Policy};
use serde::Serialize;
use std::net;
use std::{
    fmt::{Display, Formatter},
    iter,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};
use trust_dns_resolver::{lookup_ip::LookupIp, TokioAsyncResolver};
use url::{Host, Url};

use crate::{
    config,
    db::Connection,
    push::{same_registration, PushTarget, SubscriptionKeys},
    vapid,
};

lazy_static! {
    static ref RESOLVER: TokioAsyncResolver = TokioAsyncResolver::tokio_from_system_conf().unwrap();
}

#[derive(Debug)]
enum Error {
    SchemeNotAllowed,
    HostNotAllowed,
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl std::error::Error for Error {}

struct ResolveNothing;

impl Resolve for ResolveNothing {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let addrs = Box::new(iter::once(net::SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            0,
        ))) as Addrs;
        Box::pin(futures_util::future::ready(Ok(addrs)))
    }
}

pub async fn post_allowed<T: Serialize + ?Sized>(
    connection: &Connection,
    body: &T,
    topic: Option<&str>,
) -> Result<reqwest::Response> {
    let target = PushTarget::from_connection(connection)?;
    let explicitly_allowed = config::is_endpoint_allowed_by_user(&target.endpoint);
    post_with_policy(
        target.endpoint,
        body,
        topic,
        target.keys.as_ref(),
        Some(connection),
        explicitly_allowed,
    )
    .await
}

async fn post_with_policy<T: Serialize + ?Sized>(
    url: Url,
    body: &T,
    topic: Option<&str>,
    keys: Option<&SubscriptionKeys>,
    expected: Option<&Connection>,
    explicitly_allowed: bool,
) -> Result<reqwest::Response> {
    let port = match url.port() {
        Some(p) => p,
        None if url.scheme() == "http" => 80,
        None if url.scheme() == "https" => 443,
        _ => return Err(eyre!(Error::SchemeNotAllowed)),
    };

    let client = if explicitly_allowed {
        reqwest::ClientBuilder::new().redirect(Policy::none())
    } else {
        let resolved_socket_addrs = url
            .resolve_allowed()
            .await?
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect::<Vec<SocketAddr>>();

        if resolved_socket_addrs.is_empty() {
            log::info!(
                "Ignoring request to {}: no allowed ip",
                url.host_str().unwrap_or("No host")
            );
            return Err(eyre!(Error::HostNotAllowed));
        }

        reqwest::ClientBuilder::new()
            .redirect(Policy::none())
            .dns_resolver(Arc::new(ResolveNothing))
            .resolve_to_addrs(url.host_str().unwrap(), &resolved_socket_addrs)
    }
    .build()
    .unwrap();

    // That's OK to generate a new VAPID header for each request
    // It doesn't do too many calculations, and we push at most once per second.
    let vapid = vapid::get_vapid_header(url.origin()).ok();

    let mut builder = client
        .post(url)
        .header("TTL", "2592000") // 30 days
        .header("Content-Encoding", "aes128gcm") // Also retained for legacy JSON receivers
        .header("Urgency", "high");
    builder = if let Some(topic) = topic {
        builder.header("Topic", topic) // Should override previous push messages with same topic
    } else {
        builder
    };
    builder = if let Some(vapid) = vapid {
        builder.header("Authorization", vapid)
    } else {
        builder
    };
    let request = if let Some(keys) = keys {
        let plaintext = rocket::serde::json::serde_json::to_vec(body)?;
        let encrypted = keys
            .encrypt(&plaintext)
            .map_err(|code| eyre!("push encryption failed: {code}"))?;
        builder
            .header("Content-Type", "application/octet-stream")
            .body(encrypted)
            .build()?
    } else {
        builder.json(&body).build()?
    };

    // Authorize after DNS and request construction. Requests handed to HTTP can
    // remain in flight while the subscription changes.
    if let Some(expected) = expected {
        let current = crate::server::DB.get(&expected.uuid)?;
        if current.forbidden || !same_registration(expected, &current) {
            return Err(eyre!("push registration changed before request handoff"));
        }
    }
    Ok(client.execute(request).await?)
}

#[async_trait]
pub trait ResolveAllowed {
    async fn resolve_allowed(&self) -> Result<Vec<IpAddr>>;
}

#[async_trait]
impl ResolveAllowed for Url {
    async fn resolve_allowed(&self) -> Result<Vec<IpAddr>> {
        if ["http", "https"].contains(&self.scheme()) {
            self.host()
                .ok_or(Error::HostNotAllowed)?
                .resolve_allowed()
                .await
        } else {
            Err(eyre!(Error::SchemeNotAllowed))
        }
    }
}

#[async_trait]
impl ResolveAllowed for Host<&str> {
    async fn resolve_allowed(&self) -> Result<Vec<IpAddr>> {
        match self {
            Host::Domain(d) => {
                RESOLVER
                    .lookup_ip(*d)
                    .await
                    .map_err(|_| Error::HostNotAllowed)?
                    .resolve_allowed()
                    .await
            }
            Host::Ipv4(ip) if ip_rfc::global_v4(ip) => Ok(vec![IpAddr::V4(*ip)]),
            Host::Ipv6(ip) if ip_rfc::global_v6(ip) => Ok(vec![IpAddr::V6(*ip)]),
            _ => Err(eyre!(Error::HostNotAllowed)),
        }
    }
}

#[async_trait]
impl ResolveAllowed for LookupIp {
    async fn resolve_allowed(&self) -> Result<Vec<IpAddr>> {
        Ok(self.iter().filter(ip_rfc::global).collect())
    }
}

#[cfg(test)]
mod tests {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use hkdf::Hkdf;
    use rocket::serde::json::serde_json::json;
    use sha2::Sha256;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use web_push_native::p256::{self, elliptic_curve::sec1::ToEncodedPoint};

    use super::*;
    use std::str::FromStr;

    async fn read_http_request(listener: TcpListener) -> (String, Vec<u8>) {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            request.extend_from_slice(&chunk[..read]);
            if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
        let content_length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        while request.len() - header_end < content_length {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            request.extend_from_slice(&chunk[..read]);
        }
        stream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        (
            headers,
            request[header_end..header_end + content_length].to_vec(),
        )
    }

    async fn len_from_str(url: &str) -> usize {
        Url::from_str(url)
            .unwrap()
            .resolve_allowed()
            .await
            .unwrap_or(vec![])
            .len()
    }

    #[tokio::test]
    async fn test_post() {
        config::load_config(None);
        post_with_policy(
            Url::from_str("https://httpbin.org/post").unwrap(),
            &json!({"urgent": true}),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn keyed_production_http_body_decrypts_with_independent_ece_receiver() {
        const PUBLIC: &str = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
        const RECEIVER_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = format!("http://{address}/push");
        config::load_config(None);
        let server = tokio::spawn(read_http_request(listener));

        let keys = SubscriptionKeys::from_base64url(PUBLIC, AUTH).unwrap();
        post_with_policy(
            Url::from_str(&endpoint).unwrap(),
            &json!({"urgent": true}),
            Some("mollysocket"),
            Some(&keys),
            None,
            true,
        )
        .await
        .unwrap();
        let (headers, body) = server.await.unwrap();
        assert!(headers.contains("content-encoding: aes128gcm"));
        assert!(headers.contains("content-type: application/octet-stream"));

        let receiver_secret =
            p256::SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(RECEIVER_PRIVATE).unwrap())
                .unwrap();
        let receiver_public =
            p256::PublicKey::from_sec1_bytes(&URL_SAFE_NO_PAD.decode(PUBLIC).unwrap()).unwrap();
        let sender_public = p256::PublicKey::from_sec1_bytes(&body[21..86]).unwrap();
        let shared = p256::ecdh::diffie_hellman(
            receiver_secret.to_nonzero_scalar(),
            sender_public.as_affine(),
        );
        let mut info = b"WebPush: info\0".to_vec();
        info.extend_from_slice(receiver_public.to_encoded_point(false).as_bytes());
        info.extend_from_slice(sender_public.to_encoded_point(false).as_bytes());
        let mut ikm = [0_u8; 32];
        Hkdf::<Sha256>::new(
            Some(&URL_SAFE_NO_PAD.decode(AUTH).unwrap()),
            shared.raw_secret_bytes().as_ref(),
        )
        .expand(&info, &mut ikm)
        .unwrap();
        assert_eq!(
            ece_native::decrypt(ikm, body).unwrap(),
            br#"{"urgent":true}"#
        );
    }

    #[tokio::test]
    async fn keyed_encryption_failure_sends_no_http_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = format!("http://{address}/push");
        config::load_config(None);
        let keys = SubscriptionKeys::from_base64url(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "BTBZMqHH6r4Tts7J_aSIgg",
        ).unwrap();
        let error = post_with_policy(
            Url::from_str(&endpoint).unwrap(),
            &"x".repeat(5000),
            None,
            Some(&keys),
            None,
            true,
        )
        .await;
        assert!(error.is_err());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stale_registration_is_rejected_at_request_handoff_without_sending() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/push", listener.local_addr().unwrap());
        config::load_config(None);
        let uuid = format!("stale-send-{}", std::process::id());
        let expected = Connection::new(uuid.clone(), 1, "old-password".into(), endpoint.clone());
        crate::server::DB.add(&expected).unwrap();
        let rotated = Connection::new(
            uuid.clone(),
            1,
            "old-password".into(),
            endpoint.clone(),
        )
        .with_keys(
            Some("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4".into()),
            Some("AAAAAAAAAAAAAAAAAAAAAA".into()),
        );
        crate::server::DB.add(&rotated).unwrap();
        let result = post_with_policy(
            Url::from_str(&endpoint).unwrap(),
            &json!({"urgent": true}),
            Some("mollysocket"),
            None,
            Some(&expected),
            true,
        )
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "push registration changed before request handoff"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        crate::server::DB.rm(&uuid).unwrap();
    }

    #[tokio::test]
    async fn keyless_http_body_keeps_legacy_json_semantics() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = format!("http://{address}/push");
        config::load_config(None);
        let server = tokio::spawn(read_http_request(listener));
        post_with_policy(
            Url::from_str(&endpoint).unwrap(),
            &json!({"urgent": true}),
            Some("mollysocket"),
            None,
            None,
            true,
        )
        .await
        .unwrap();
        let (headers, body) = server.await.unwrap();
        assert!(headers.contains("content-type: application/json"));
        assert!(headers.contains("content-encoding: aes128gcm"));
        assert_eq!(body, br#"{"urgent":true}"#);
    }

    /*
    #[tokio::test]
    async fn test_post_localhost() {
        env::set_var("MOLLY_ALLOWED_ENDPOINTS", "[\"http://127.0.0.1:8001\"]");
        env::set_var(
            "MOLLY_VAPID_PRIVKEY",
            "DSqYuWchrB6yIMYJtidvqANeRQic4uWy34afzZRsZnI",
        );
        config::load_config(None);
        post_with_policy(
            Url::from_str("http://127.0.0.1:8001/test").unwrap(),
            &json!({"urgent": true}),
            None,
            None,
            true,
            None,
        )
        .await
        .unwrap();
    }*/

    #[tokio::test]
    async fn test_not_allowed() {
        config::load_config(None);
        assert_eq!(len_from_str("unix://signal.org").await, 0);
        assert_eq!(len_from_str("http://127.1").await, 0);
        assert_eq!(len_from_str("http://localhost").await, 0);
        assert_eq!(len_from_str("http://[::1]").await, 0);
        assert_eq!(len_from_str("http://10.10.1.1").await, 0);
        assert_eq!(len_from_str("http://[fc01::2]").await, 0);
    }

    #[tokio::test]
    async fn test_allowed() {
        config::load_config(None);
        assert!(len_from_str("http://signal.org").await.gt(&0));
        assert!(len_from_str("http://signal.org:8080").await.gt(&0));
        assert!(len_from_str("https://signal.org").await.gt(&0));
        assert!(len_from_str("http://18.244.114.115").await.gt(&0));
        assert!(
            len_from_str("http://[2600:9000:2550:ae00:13:5d53:5740:93a1]")
                .await
                .gt(&0)
        );
    }
}
