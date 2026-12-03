//! Transport bounds shared by inference and catalog fetches.
//! Redirects are refused: a redirect would replay the `x-api-key` header,
//! which is not one an HTTP client strips, and the whole conversation body.

use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The official SDKs' default request timeout. Bound inactivity, not total
/// generation time: a long reply can keep making progress for longer.
pub const READ_TIMEOUT: Duration = Duration::from_secs(600);

pub fn client() -> reqwest::Client {
    client_builder().build().expect("Anthropic HTTP client")
}

pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .tls_built_in_webpki_certs(true)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
}

/// Bound bytes before decoding. A display-only truncation after `.text()`
/// would still download and allocate the entire untrusted response body.
pub async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        bail!("anthropic: HTTP response body exceeds {limit} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("anthropic: reading HTTP response body")?
    {
        if chunk.len() > limit.saturating_sub(body.len()) {
            bail!("anthropic: HTTP response body exceeds {limit} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Read, Write};

    fn read_request(stream: &mut std::net::TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = std::io::BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
    }

    fn respond(response: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            let _ = stream.write_all(response.as_bytes());
        });
        url
    }

    fn local_client() -> reqwest::Client {
        client_builder().no_proxy().build().unwrap()
    }

    #[test]
    fn client_builder_explicitly_selects_rustls() {
        // Native TLS cannot configure a TLS 1.3 ceiling. This must keep working
        // even when another dependency enables reqwest's default TLS feature.
        client_builder()
            .max_tls_version(reqwest::tls::Version::TLS_1_3)
            .build()
            .unwrap();
    }

    #[tokio::test]
    async fn refuses_redirects_instead_of_replaying_post_bodies() {
        let url = respond(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:9/must-not-follow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let response = local_client()
            .post(url)
            .json(&serde_json::json!({"messages": "synthetic-conversation"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
    }

    #[tokio::test]
    async fn bounds_announced_and_unannounced_response_bodies() {
        for response in [
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        ] {
            let response = local_client().get(respond(response)).send().await.unwrap();
            let error = read_body(response, 4).await.unwrap_err();
            assert!(error.to_string().contains("exceeds 4 bytes"), "{error}");
        }
        let response = local_client()
            .get(respond(
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(read_body(response, 5).await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn response_read_inactivity_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n");
            std::thread::sleep(Duration::from_millis(150));
        });
        let response = client_builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(20))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        let error = read_body(response, 5).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout),
            "{error:#}"
        );
        peer.join().unwrap();
    }
}
