//! Shared private OCS request helpers for the chat and room client modules.

use std::collections::BTreeMap;

use reqwest::{Method, header::HeaderMap};
use serde::Serialize;
use serde_json::Value;

use super::{
    ApiRequest, Client, MAX_JSON_RESPONSE_BYTES, MAX_WRITE_RESPONSE_BYTES, RawResponse,
    SessionAuth, validate_void,
};
use crate::error::ApiError;

pub(super) fn token_path(prefix: &str, token: &str, suffix: &str) -> String {
    format!(
        "ocs/v2.php/apps/spreed/api/{prefix}/{}{suffix}",
        crate::server::percent_encode(token)
    )
}

pub(super) fn format_query() -> BTreeMap<String, String> {
    let mut query = BTreeMap::new();
    query.insert("format".to_owned(), "json".to_owned());
    query
}

pub(super) fn encode_json<T: Serialize>(
    operation: &'static str,
    value: &T,
) -> Result<Vec<u8>, ApiError> {
    serde_json::to_vec(value).map_err(|_| ApiError::parse(operation, "Failed to encode request"))
}

impl Client {
    fn ocs_api_request<'a>(
        &self,
        auth: &'a SessionAuth,
        method: Method,
        path: &str,
        query: BTreeMap<String, String>,
        body: Option<Vec<u8>>,
    ) -> ApiRequest<'a> {
        let max_body = if method == Method::GET {
            MAX_JSON_RESPONSE_BYTES
        } else {
            MAX_WRITE_RESPONSE_BYTES
        };
        let url = self.inner.installation.endpoint(path, &query);
        let request = ApiRequest::authenticated(
            auth,
            method,
            url,
            max_body,
            self.inner.options.request_timeout,
        );
        match body {
            Some(body) => request.with_body(body),
            None => request,
        }
    }

    pub(super) async fn ocs_execute(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        method: Method,
        path: &str,
        query: BTreeMap<String, String>,
        body: Option<Vec<u8>>,
    ) -> Result<RawResponse, ApiError> {
        let request = self.ocs_api_request(auth, method, path, query, body);
        self.execute(operation, request).await
    }

    /// Executes a POST that may answer 409 with a bounded active-session
    /// conflict envelope. No other call site opts into reading error bodies.
    pub(super) async fn ocs_execute_conflict(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        path: &str,
        body: Vec<u8>,
    ) -> Result<RawResponse, ApiError> {
        let request = self
            .ocs_api_request(auth, Method::POST, path, format_query(), Some(body))
            .with_conflict_body();
        self.execute(operation, request).await
    }

    pub(super) async fn ocs_get_payload(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        path: &str,
        query: BTreeMap<String, String>,
    ) -> Result<(HeaderMap, Option<Value>), ApiError> {
        self.ocs_execute(operation, auth, Method::GET, path, query, None)
            .await?
            .into_ocs(operation)
    }

    pub(super) async fn ocs_write_payload(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        method: Method,
        path: &str,
        query: BTreeMap<String, String>,
        body: Option<Vec<u8>>,
    ) -> Result<Option<Value>, ApiError> {
        let raw = self
            .ocs_execute(operation, auth, method, path, query, body)
            .await?;
        let (_, data) = raw.into_ocs(operation)?;
        Ok(data)
    }

    pub(super) async fn ocs_void(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        tolerate_not_found: bool,
    ) -> Result<(), ApiError> {
        let raw = self
            .ocs_execute(operation, auth, method, path, format_query(), body)
            .await?;
        validate_void(operation, &raw, tolerate_not_found)
    }

    /// Strict void call carrying extra query parameters (attendee-scoped
    /// DELETE endpoints). Tolerant 404 endpoints never need extra query keys.
    pub(super) async fn ocs_void_query(
        &self,
        operation: &'static str,
        auth: &SessionAuth,
        method: Method,
        path: &str,
        query: BTreeMap<String, String>,
        body: Option<Vec<u8>>,
    ) -> Result<(), ApiError> {
        let raw = self
            .ocs_execute(operation, auth, method, path, query, body)
            .await?;
        validate_void(operation, &raw, false)
    }
}
