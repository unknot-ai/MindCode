use async_trait::async_trait;
use futures::stream::{Stream, StreamExt};
use serde_json::Value;
use std::pin::Pin;
use std::time::Duration;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, String>> + Send>>;

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: ByteStream,
}

/// The one HTTP operation providers need. `Err` is a transport failure.
#[async_trait]
pub trait HttpClient: Send + Sync {
    async fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<HttpResponse, String>;
}

pub struct ReqwestClient {
    client: reqwest::Client,
}

fn redirect_policy(protected_url: &str) -> reqwest::redirect::Policy {
    let protected_url = protected_url.to_string();
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt
            .previous()
            .first()
            .is_some_and(|url| url.as_str() == protected_url)
        {
            attempt.stop()
        } else {
            reqwest::redirect::Policy::default().redirect(attempt)
        }
    })
}

impl ReqwestClient {
    /// `idle_timeout` bounds the wait for the response head and for each
    /// further piece of the body, not the request as a whole.
    pub fn new(connect_timeout: Duration, idle_timeout: Duration) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(idle_timeout)
            .redirect(redirect_policy(&format!(
                "{}/responses",
                crate::openai::CODEX_BASE_URL
            )))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { client })
    }
}

#[async_trait]
impl HttpClient for ReqwestClient {
    async fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<HttpResponse, String> {
        let mut request = self
            .client
            .post(url)
            .header("content-type", "application/json")
            .body(body.to_string());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
            .collect();
        let body = response.bytes_stream().map(|chunk| {
            chunk
                .map(|bytes| bytes.to_vec())
                .map_err(|error| error.to_string())
        });
        Ok(HttpResponse {
            status,
            headers,
            body: Box::pin(body),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn codex_redirects_do_not_forward_credentials_or_request_bodies() {
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", origin.local_addr().unwrap());
        let location = format!("http://{}/capture", target.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await.unwrap();
            let mut received = Vec::new();
            while !received.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let mut buffer = [0; 2048];
                let size = stream.read(&mut buffer).await.unwrap();
                assert!(size > 0);
                received.extend_from_slice(&buffer[..size]);
            }
            stream.write_all(format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();
        });
        let client = ReqwestClient {
            client: reqwest::Client::builder()
                .redirect(redirect_policy(&endpoint))
                .build()
                .unwrap(),
        };
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            client.post(
                &endpoint,
                &[
                    ("authorization".into(), "Bearer fixture-secret".into()),
                    ("chatgpt-account-id".into(), "fixture-account".into()),
                ],
                &serde_json::json!({"input":"private conversation"}),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status, 307);
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        server.await.unwrap();
    }
}
