//! Transport shared by the authenticated feed providers.

use reqwest::{Client, Response, redirect::Policy};
use serde::de::DeserializeOwned;
use std::time::Duration;

const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_AUTH_BYTES: usize = 64 * 1024;

pub fn client() -> anyhow::Result<Client> {
    Ok(Client::builder()
        .user_agent("PandaReader/0.1")
        .timeout(Duration::from_secs(30))
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many provider redirects");
            }
            // API credentials can be in custom headers or a POST body.
            if let Some(original) = attempt.previous().first()
                && original.origin() != attempt.url().origin()
            {
                return attempt.error(
                    "provider redirected to a different origin; configure its final API URL",
                );
            }
            attempt.follow()
        }))
        .build()?)
}

pub async fn json<T: DeserializeOwned>(response: Response) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(
        &read_body(response, MAX_JSON_BYTES).await?,
    )?)
}

pub async fn read_body(mut response: Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        anyhow::bail!("Provider response exceeds the {limit}-byte limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        // Also check decoded bytes when compression or chunking hides the size.
        if chunk.len() > limit - bytes.len() {
            anyhow::bail!("Provider response exceeds the {limit}-byte limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn respond(reply: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream.write_all(&reply).unwrap();
        });
        (url, server)
    }

    #[test]
    fn rejects_chunked_response_over_limit() {
        let (url, server) = respond(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n".to_vec(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(async {
            let response = client().unwrap().get(url).send().await.unwrap();
            read_body(response, 5).await.unwrap_err()
        });
        assert!(error.to_string().contains("5-byte limit"));
        server.join().unwrap();
    }

    #[test]
    fn rejects_cross_origin_redirect_before_sending_credentials() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let (url, server) = respond(
            format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", target.local_addr().unwrap()).into_bytes(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime.block_on(async {
            client()
                .unwrap()
                .get(url)
                .header("X-Auth-Token", "test-secret")
                .send()
                .await
                .unwrap_err()
        });
        assert!(error.is_redirect());
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        server.join().unwrap();
    }
}
