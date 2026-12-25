use std::time::Duration;

use reqwest::Method;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::error::{ApiError, ApiResult};

/// REST client for the SyncLLM service.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    token: String,
}

impl Client {
    pub fn new(url: &str, token: &str) -> ApiResult<Self> {
        let url = url.trim_end_matches('/');
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| ApiError::invalid(format!("service URL {url:?}: {e}")))?;
        let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if parsed.scheme() != "https" && !local {
            return Err(ApiError::invalid(
                "the service URL must use https, because each request carries the token",
            ));
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            // A redirect could carry a request body to another host.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ApiError::unavailable(e.to_string()))?;
        Ok(Client {
            http,
            url: url.into(),
            token: token.trim().into(),
        })
    }

    pub async fn memory(&self, operation: &str, input: &Value) -> ApiResult<Value> {
        self.send(
            Method::POST,
            &format!("/v1/memory/{operation}"),
            Some(input),
        )
        .await
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> ApiResult<T> {
        self.send(Method::GET, path, None::<&()>).await
    }

    pub async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> ApiResult<T> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(body);
        }
        let unreachable = |e: reqwest::Error| {
            ApiError::unavailable(format!("cannot reach {}: {}", self.url, e.without_url()))
        };
        let response = request.send().await.map_err(unreachable)?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(unreachable)?;
        if status.is_success() {
            return serde_json::from_slice(&bytes)
                .map_err(|e| ApiError::invalid(format!("unexpected response: {e}")));
        }
        Err(serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            // A proxy in front of the service answered.
            let message = format!("{} answered with HTTP {status}", self.url);
            if status.is_server_error() {
                ApiError::unavailable(message)
            } else {
                ApiError::invalid(message)
            }
        }))
    }
}
