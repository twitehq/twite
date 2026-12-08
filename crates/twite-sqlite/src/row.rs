//! Rows of the table, and their conversions from and to task records.

use std::fmt::Display;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use diesel::prelude::*;
use diesel::result::Error as DieselError;
use diesel::sqlite::Sqlite;
use jiff::Timestamp;
use twite_runtime::task::store::{
    Idempotency, StoredRequest, StoredResponse, TaskRecord, TaskUpdate,
};
use uuid::Uuid;

use crate::schema::twite_tasks;

/// A task without its bodies: what most queries read.
#[derive(Debug, Queryable, Selectable, Insertable)]
#[diesel(table_name = twite_tasks, check_for_backend(Sqlite))]
pub(crate) struct Head {
    id: String,
    route: String,
    path: String,
    status: String,
    created_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    retry_of: Option<String>,
    idempotency_key: Option<String>,
    fingerprint: Option<Vec<u8>>,
}

/// A task with its request and result.
#[derive(Debug, Queryable, Selectable, Insertable)]
#[diesel(table_name = twite_tasks, check_for_backend(Sqlite))]
pub(crate) struct Row {
    #[diesel(embed)]
    head: Head,
    request_method: Option<String>,
    request_uri: Option<String>,
    request_headers: Option<Vec<u8>>,
    request_body: Option<Vec<u8>>,
    result_status: Option<i32>,
    result_headers: Option<Vec<u8>>,
    result_body: Option<Vec<u8>>,
}

/// The columns a [`TaskUpdate`] sets. Unset ones are left as they are.
#[derive(Debug, AsChangeset)]
#[diesel(table_name = twite_tasks)]
pub(crate) struct Changes {
    status: String,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    result_status: Option<i32>,
    result_headers: Option<Vec<u8>>,
    result_body: Option<Vec<u8>>,
}

impl Head {
    /// The record, without its request and result.
    pub(crate) fn into_record(self) -> Result<TaskRecord, DieselError> {
        let idempotency = match (self.idempotency_key, self.fingerprint) {
            (Some(key), Some(fingerprint)) => Some(Idempotency {
                key,
                fingerprint: fingerprint
                    .try_into()
                    .map_err(|_| invalid("fingerprint", "a fingerprint is 32 bytes"))?,
            }),
            _ => None,
        };
        Ok(TaskRecord {
            id: uuid("id", &self.id)?,
            route: self.route,
            path: self.path,
            status: self
                .status
                .parse()
                .map_err(|error| invalid("status", error))?,
            created_at: timestamp("created_at", self.created_at)?,
            started_at: self
                .started_at
                .map(|micros| timestamp("started_at", micros))
                .transpose()?,
            finished_at: self
                .finished_at
                .map(|micros| timestamp("finished_at", micros))
                .transpose()?,
            retry_of: self.retry_of.map(|id| uuid("retry_of", &id)).transpose()?,
            idempotency,
            request: None,
            result: None,
        })
    }
}

impl Row {
    /// The row of a new task.
    pub(crate) fn new(record: &TaskRecord) -> Self {
        let request = record.request.as_ref();
        let result = record.result.as_ref();
        Self {
            head: Head {
                id: record.id.to_string(),
                route: record.route.clone(),
                path: record.path.clone(),
                status: record.status.as_str().to_owned(),
                created_at: micros(record.created_at),
                started_at: record.started_at.map(micros),
                finished_at: record.finished_at.map(micros),
                retry_of: record.retry_of.map(|id| id.to_string()),
                idempotency_key: record.idempotency.as_ref().map(|i| i.key.clone()),
                fingerprint: record.idempotency.as_ref().map(|i| i.fingerprint.to_vec()),
            },
            request_method: request.map(|request| request.method.as_str().to_owned()),
            request_uri: request.map(|request| request.uri.to_string()),
            request_headers: request.map(|request| encode_headers(&request.headers)),
            request_body: request.map(|request| request.body.to_vec()),
            result_status: result.map(|result| i32::from(result.status.as_u16())),
            result_headers: result.map(|result| encode_headers(&result.headers)),
            result_body: result.map(|result| result.body.to_vec()),
        }
    }

    /// The record, with its request and result.
    pub(crate) fn into_record(self) -> Result<TaskRecord, DieselError> {
        let request = match (
            self.request_method,
            self.request_uri,
            self.request_headers,
            self.request_body,
        ) {
            (Some(method), Some(uri), Some(headers), Some(body)) => Some(StoredRequest {
                method: Method::from_bytes(method.as_bytes())
                    .map_err(|error| invalid("request_method", error))?,
                uri: uri
                    .parse::<Uri>()
                    .map_err(|error| invalid("request_uri", error))?,
                headers: decode_headers(&headers)
                    .map_err(|error| invalid("request_headers", error))?,
                body: Bytes::from(body),
            }),
            _ => None,
        };
        let result = match (self.result_status, self.result_headers, self.result_body) {
            (Some(status), Some(headers), Some(body)) => Some(StoredResponse {
                status: u16::try_from(status)
                    .ok()
                    .and_then(|status| StatusCode::from_u16(status).ok())
                    .ok_or_else(|| invalid("result_status", status))?,
                headers: decode_headers(&headers)
                    .map_err(|error| invalid("result_headers", error))?,
                body: Bytes::from(body),
            }),
            _ => None,
        };
        Ok(TaskRecord {
            request,
            result,
            ..self.head.into_record()?
        })
    }
}

impl Changes {
    /// The columns `update` sets.
    pub(crate) fn new(update: &TaskUpdate) -> Self {
        let result = update.result.as_ref();
        Self {
            status: update.status.as_str().to_owned(),
            started_at: update.started_at.map(micros),
            finished_at: update.finished_at.map(micros),
            result_status: result.map(|result| i32::from(result.status.as_u16())),
            result_headers: result.map(|result| encode_headers(&result.headers)),
            result_body: result.map(|result| result.body.to_vec()),
        }
    }
}

/// A timestamp as the table keeps it.
pub(crate) fn micros(timestamp: Timestamp) -> i64 {
    timestamp.as_microsecond()
}

fn timestamp(column: &str, micros: i64) -> Result<Timestamp, DieselError> {
    Timestamp::from_microsecond(micros).map_err(|error| invalid(column, error))
}

fn uuid(column: &str, id: &str) -> Result<Uuid, DieselError> {
    Uuid::try_parse(id).map_err(|error| invalid(column, error))
}

/// The error for a column whose value does not read back.
fn invalid(column: &str, error: impl Display) -> DieselError {
    DieselError::DeserializationError(format!("invalid `{column}`: {error}").into())
}

fn encode_headers(headers: &HeaderMap) -> Vec<u8> {
    let pairs: Vec<(&str, &[u8])> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect();
    serde_json::to_vec(&pairs).expect("headers serialize to JSON")
}

fn decode_headers(bytes: &[u8]) -> Result<HeaderMap, Box<dyn std::error::Error + Send + Sync>> {
    let pairs: Vec<(String, Vec<u8>)> = serde_json::from_slice(bytes)?;
    let mut headers = HeaderMap::with_capacity(pairs.len());
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_bytes(&value)?,
        );
    }
    Ok(headers)
}
