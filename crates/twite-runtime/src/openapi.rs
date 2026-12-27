//! [`OpenApi`]: the application's endpoints as an OpenAPI document.
//!
//! Every endpoint documents itself from its types: its extractors make the
//! request, such as [`Json<T>`](crate::extract::Json) a JSON body of `T`'s
//! schema, and its response type the responses. Types sent as JSON derive
//! [`schemars::JsonSchema`] next to `serde`'s traits:
//!
//! ```
//! use schemars::JsonSchema;
//! use serde::{Deserialize, Serialize};
//! use twite_runtime::Router;
//! use twite_runtime::endpoint::EndpointExt as _;
//! use twite_runtime::extract::Json;
//! use twite_runtime::openapi::OpenApi;
//!
//! /// A text to embed.
//! #[derive(Deserialize, JsonSchema)]
//! struct Text {
//!     text: String,
//! }
//!
//! /// The text's embedding.
//! #[derive(Serialize, JsonSchema)]
//! struct Embedding {
//!     vector: Vec<f32>,
//! }
//!
//! async fn embed(Json(text): Json<Text>) -> Json<Embedding> {
//!     Json(Embedding {
//!         vector: vec![0.5; text.text.len()],
//!     })
//! }
//!
//! let app: Router = Router::new()
//!     .route("/embed", embed.summary("Embeds a text"))
//!     .openapi(OpenApi::new("embedder", "1.0.0"));
//! ```
//!
//! The application then serves the document at `/openapi.json` and, with a
//! UI feature, a page to browse it at `/docs`: `scalar` for
//! [Scalar](https://scalar.com), `swagger` for
//! [Swagger UI](https://swagger.io/tools/swagger-ui), or `redoc` for
//! [`ReDoc`](https://redocly.com/docs/redoc). Each builds its UI into the
//! binary, so the page works offline, and only one may be enabled: the
//! application picks it, and libraries built on twite leave them off. They are
//! routes of the router from the call to
//! [`Router::openapi`](crate::Router::openapi) on, so layers added after it,
//! such as authentication, apply to them too.
//!
//! Batch endpoints document
//! one item's request and response, and task endpoints their `202 Accepted`
//! answer and their task routes. Every endpoint documents the errors its
//! limits cause.
//!
//! The extractors and replies are a closed set, so every endpoint is
//! documented exactly; anything else is a plain axum route, which the document
//! leaves out.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use aide::generate::{GenContext, in_context};
use aide::openapi::{
    self as spec, MediaType, Operation, Parameter, ParameterData, ParameterSchemaOrContent,
    ReferenceOr, Response, SchemaObject,
};
use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use schemars::JsonSchema;
use twite_core::Error;

use crate::sealed::Spec;

/// The OpenAPI document of an application, and where it is served.
///
/// An application setting of [`Router::openapi`](crate::Router::openapi). See
/// the [module documentation](self).
#[derive(Debug, Clone)]
#[must_use]
pub struct OpenApi {
    info: spec::Info,
    path: Cow<'static, str>,
    docs_path: Option<Cow<'static, str>>,
}

// The UI features are exclusive: only one page is served. The builds with
// every feature opt out: docs.rs's with `docsrs` for the crate it documents
// and `twite_any_ui` for the crates it depends on, and the CI's with
// `twite_any_ui`.
#[cfg(all(
    not(any(docsrs, twite_any_ui)),
    any(
        all(feature = "scalar", feature = "swagger"),
        all(feature = "scalar", feature = "redoc"),
        all(feature = "swagger", feature = "redoc"),
    ),
))]
compile_error!("enable only one of the `scalar`, `swagger` and `redoc` features");

/// Whether a UI feature is enabled, so the page is served.
const UI: bool = cfg!(any(
    feature = "scalar",
    feature = "swagger",
    feature = "redoc"
));

impl OpenApi {
    /// Where the page to browse the document is served unless set with
    /// [`docs_path`](Self::docs_path), or turned off with
    /// [`without_docs`](Self::without_docs).
    pub const DEFAULT_DOCS_PATH: &str = "/docs";
    /// Where the document is served unless set with [`path`](Self::path).
    pub const DEFAULT_PATH: &str = "/openapi.json";

    /// A document of the service `title`, at `version`.
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            info: spec::Info {
                title: title.into(),
                version: version.into(),
                ..spec::Info::default()
            },
            path: Cow::Borrowed(Self::DEFAULT_PATH),
            docs_path: Some(Cow::Borrowed(Self::DEFAULT_DOCS_PATH)),
        }
    }

    /// Sets the service's description, which may use Markdown.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.info.description = Some(description.into());
        self
    }

    /// Sets where the document is served, `/openapi.json` unless set.
    pub fn path(mut self, path: impl Into<Cow<'static, str>>) -> Self {
        self.path = path.into();
        self
    }

    /// Sets where the page to browse the document is served, `/docs` unless
    /// set. There is a page only with a UI feature: `scalar`, `swagger` or
    /// `redoc`.
    pub fn docs_path(mut self, path: impl Into<Cow<'static, str>>) -> Self {
        self.docs_path = Some(path.into());
        self
    }

    /// Serves no page to browse the document, even with a UI feature.
    pub fn without_docs(mut self) -> Self {
        self.docs_path = None;
        self
    }

    /// The paths of the routes it adds to the application.
    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> + '_ {
        let docs = self.docs_path.as_deref().filter(|_| UI);
        std::iter::once(&*self.path).chain(docs)
    }

    /// The routes serving the document, which [`finish`](Self::finish) makes
    /// when the application is built and the routes then read from
    /// `document`.
    pub(crate) fn routes<S>(&self, document: Arc<OnceLock<Bytes>>) -> axum::Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        let serve = move || {
            let json = document.get().cloned();
            async move {
                match json {
                    Some(json) => ([(CONTENT_TYPE, "application/json")], json).into_response(),
                    None => {
                        Error::unavailable("The API document is not built yet.").into_response()
                    }
                }
            }
        };
        let router = axum::Router::new().route(&self.path, get(serve));
        let Some(docs_path) = &self.docs_path else {
            return router;
        };
        // Relative, so the page works under a prefix the application is
        // nested or proxied at.
        match page(
            &in_script(&relative(docs_path, &self.path)),
            &self.info.title,
        ) {
            Some(html) => {
                let html = Bytes::from(html);
                router.route(
                    docs_path,
                    get(move || async move { axum::response::Html(html) }),
                )
            }
            None => router,
        }
    }

    /// The document of `operations`, as JSON.
    pub(crate) fn finish(&self, operations: Vec<Documented>) -> Bytes {
        let document = self.document(operations);
        Bytes::from(serde_json::to_vec(&document).expect("documents serialize"))
    }

    fn document(&self, operations: Vec<Documented>) -> spec::OpenApi {
        // Schemas are collected in the thread's generation context until
        // `finish_api` moves them into the document, so every operation is
        // generated here, on one thread, at once.
        let mut ids = HashSet::new();
        let operations: Vec<_> = in_context(|ctx| {
            // Schemas in OpenAPI 3.1's dialect, JSON Schema 2020-12, such as
            // `prefixItems` for a tuple, collected as components.
            ctx.schema = schemars::SchemaGenerator::new(
                schemars::generate::SchemaSettings::draft2020_12().with(|settings| {
                    settings.inline_subschemas = false;
                    settings.definitions_path = "#/components/schemas/".into();
                }),
            );
            operations
                .into_iter()
                .map(|documented| {
                    let mut operation = (documented.generate)(ctx);
                    let path = rename_task_id(&documented.path, &mut operation);
                    add_path_parameters(&path, &mut operation);
                    let path = template(&path);
                    dedupe_parameters(&mut operation);
                    // Ids are unique in a document: a taken one gets the
                    // first free number, such as `post_text_to_speech_2`.
                    let id = operation_id(documented.method, &path);
                    let mut unique = id.clone();
                    let mut number = 2;
                    while ids.contains(&unique) {
                        unique = format!("{id}_{number}");
                        number += 1;
                    }
                    ids.insert(unique.clone());
                    operation.operation_id = Some(unique);
                    (path, documented.method, operation)
                })
                .collect()
        });
        let mut docs = aide::axum::ApiRouter::<()>::new();
        // Each at its own path: see `check_paths`.
        for (path, method, operation) in operations {
            docs = docs.api_route_docs(
                &path,
                aide::axum::routing::ApiMethodDocs::new(method, operation),
            );
        }
        let mut document = spec::OpenApi {
            info: self.info.clone(),
            // The application's root, relative to the document, so that the
            // paths resolve under a prefix it is served at, such as `/api`.
            servers: vec![spec::Server {
                url: relative(&self.path, "/").trim_end_matches('/').to_owned(),
                ..spec::Server::default()
            }],
            ..spec::OpenApi::default()
        };
        let _ = docs.finish_api(&mut document);
        document
    }
}

/// Panics if two of `operations`, distinct routes to the application, have
/// one path in the document, which can show only one of them: such as
/// `/a/{*rest}` and `/a/{rest}`, or `/a/{{b}}` and `/a/%7Bb%7D`.
pub(crate) fn check_paths(operations: &[Documented]) {
    let mut seen = HashMap::new();
    for documented in operations {
        let path = template(&documented.path);
        if let Some(other) = seen.insert((path.clone(), documented.method), &documented.path) {
            panic!(
                "the routes `{other}` and `{}` are both `{} {path}` in the API document: \
                 change one",
                documented.path,
                documented.method.to_uppercase(),
            );
        }
    }
}

/// The function generating an operation.
type Generate = Arc<dyn Fn(&mut GenContext) -> Operation + Send + Sync>;

/// An operation of the application, generated when its document is.
#[derive(Clone)]
pub(crate) struct Documented {
    pub(crate) path: String,
    method: &'static str,
    generate: Generate,
}

impl Documented {
    /// The operation of `method`, lowercase, at `path`.
    pub(crate) fn new(
        method: &'static str,
        path: impl Into<String>,
        generate: impl Fn(&mut GenContext) -> Operation + Send + Sync + 'static,
    ) -> Self {
        Self {
            path: path.into(),
            method,
            generate: Arc::new(generate),
        }
    }

    /// The `POST` operation at `path`, which `describe` writes, such as a
    /// handler's.
    pub(crate) fn post(path: impl Into<String>, describe: fn(&mut Spec<'_>)) -> Self {
        Self::new("post", path, move |ctx| {
            let mut operation = Operation::default();
            describe(&mut Spec::operation(ctx, &mut operation));
            operation
        })
    }

    /// Changes the operation once it is generated.
    pub(crate) fn map(
        self,
        change: impl Fn(&mut GenContext, &mut Operation) + Send + Sync + 'static,
    ) -> Self {
        let generate = self.generate;
        Self {
            generate: Arc::new(move |ctx| {
                let mut operation = generate(ctx);
                change(ctx, &mut operation);
                operation
            }),
            ..self
        }
    }

    /// Generates the operation.
    pub(crate) fn generate(&self, ctx: &mut GenContext) -> Operation {
        (self.generate)(ctx)
    }

    /// The operation with its path under `prefix`, for a nested router.
    pub(crate) fn nest(self, prefix: &str) -> Self {
        Self {
            path: crate::routing::nested_path(prefix, &self.path),
            ..self
        }
    }
}

/// Adds a response for `status`, or the default response, merged with the
/// one the operation has: both descriptions, and for a content type both
/// have, either schema. Either, not exactly one: a body may match both.
pub(crate) fn merge_response(
    operation: &mut Operation,
    status: Option<spec::StatusCode>,
    response: Response,
) {
    let responses = operation.responses.get_or_insert_with(Default::default);
    let existing = match &status {
        Some(status) => responses.responses.get_mut(status),
        None => responses.default.as_mut(),
    };
    let Some(ReferenceOr::Item(existing)) = existing else {
        return set_response(operation, status, response);
    };
    if *existing == response {
        return;
    }
    if existing.description != response.description {
        existing.description = format!("{} Or: {}", existing.description, response.description);
    }
    for (content_type, media) in response.content {
        match existing.content.get_mut(&content_type) {
            Some(current) => {
                if let (Some(current), Some(added)) = (&mut current.schema, media.schema) {
                    current.json_schema = either(&current.json_schema, &added.json_schema);
                }
            }
            None => {
                existing.content.insert(content_type, media);
            }
        }
    }
}

/// Sets the response for `status`, or the default response.
pub(crate) fn set_response(
    operation: &mut Operation,
    status: Option<spec::StatusCode>,
    response: Response,
) {
    let responses = operation.responses.get_or_insert_with(Default::default);
    match status {
        Some(status) => {
            responses
                .responses
                .insert(status, ReferenceOr::Item(response));
        }
        None => responses.default = Some(ReferenceOr::Item(response)),
    }
}

/// Sets the request body: of `content_type`, with `schema`.
pub(crate) fn set_body(
    ctx: &mut GenContext,
    operation: &mut Operation,
    content_type: &str,
    schema: schemars::Schema,
) {
    let description = ctx
        .resolve_schema(&schema)
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let mut body = spec::RequestBody {
        description,
        required: true,
        ..spec::RequestBody::default()
    };
    body.content.insert(
        content_type.to_owned(),
        MediaType {
            schema: Some(SchemaObject {
                json_schema: schema,
                example: None,
                external_docs: None,
            }),
            ..MediaType::default()
        },
    );
    operation.request_body = Some(ReferenceOr::Item(body));
}

/// Sets the `200 OK` response, a reply's.
pub(crate) fn set_ok(operation: &mut Operation, response: Response) {
    set_response(operation, Some(spec::StatusCode::Code(200)), response);
}

/// The schema of binary content, such as a file.
pub(crate) fn binary() -> schemars::Schema {
    schemars::json_schema!({"type": "string", "format": "binary"})
}

/// A JSON response of `T`'s schema.
pub(crate) fn json_response<T: JsonSchema>(ctx: &mut GenContext, description: &str) -> Response {
    content_response(
        ctx.schema.subschema_for::<T>(),
        "application/json",
        description,
    )
}

/// An error response, of [`Error`]'s schema.
pub(crate) fn error_response(ctx: &mut GenContext, description: &str) -> Response {
    json_response::<Error>(ctx, description)
}

/// A response of `content_type` whose content has `schema`.
pub(crate) fn content_response(
    schema: schemars::Schema,
    content_type: &str,
    description: &str,
) -> Response {
    let mut response = Response {
        description: description.to_owned(),
        ..Response::default()
    };
    response.content.insert(
        content_type.to_owned(),
        MediaType {
            schema: Some(SchemaObject {
                json_schema: schema,
                example: None,
                external_docs: None,
            }),
            ..MediaType::default()
        },
    );
    response
}

/// A schema either of two match: their alternatives, once each, in one
/// `anyOf`, or one of them if they are the same.
fn either(current: &schemars::Schema, added: &schemars::Schema) -> schemars::Schema {
    fn alternatives(schema: &schemars::Schema) -> Vec<serde_json::Value> {
        match schema.get("anyOf").and_then(serde_json::Value::as_array) {
            Some(alternatives) if schema.as_object().is_some_and(|object| object.len() == 1) => {
                alternatives.clone()
            }
            _ => vec![schema.clone().to_value()],
        }
    }
    let mut all = alternatives(current);
    for alternative in alternatives(added) {
        if !all.contains(&alternative) {
            all.push(alternative);
        }
    }
    match <[serde_json::Value; 1]>::try_from(all) {
        Ok([only]) => only.try_into().unwrap_or_else(|_| current.clone()),
        Err(all) => schemars::json_schema!({"anyOf": all}),
    }
}

/// Adds the errors an endpoint's limits cause: a body too large, and the
/// [`busy_errors`].
pub(crate) fn limit_errors(ctx: &mut GenContext, operation: &mut Operation) {
    add_errors(
        ctx,
        operation,
        &[(413, "The request body is larger than the endpoint accepts.")],
    );
    busy_errors(ctx, operation);
}

/// Adds the errors of every route within the application's limits: an
/// internal error, such as a reply that does not serialize or a temporary
/// file that cannot be made, an overload, or a model still loading, and a
/// timeout.
pub(crate) fn busy_errors(ctx: &mut GenContext, operation: &mut Operation) {
    add_errors(
        ctx,
        operation,
        &[
            (500, "An internal error."),
            (
                503,
                "The service is unavailable, such as while a model loads, or overloaded.",
            ),
            (504, "The request did not finish in time."),
        ],
    );
}

/// A piece of a route's path, as axum's router reads it.
enum Piece<'a> {
    /// Text matched as is, `{{` and `}}` being single braces.
    Literal(&'a str),
    /// A capture, `{name}`, or a wildcard, `{*name}`: its name.
    Capture(&'a str),
}

/// The pieces of a route's path.
fn pieces(path: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = path;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{{") {
            pieces.push(Piece::Literal("{"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("}}") {
            pieces.push(Piece::Literal("}"));
            rest = after;
        } else if let Some(after) = rest.strip_prefix('{')
            && let Some((name, after)) = after.split_once('}')
        {
            pieces.push(Piece::Capture(name.trim_start_matches('*')));
            rest = after;
        } else {
            // Past the first character, whatever its length, as a lone
            // brace is matched as is.
            let first = rest.chars().next().map_or(1, char::len_utf8);
            let end = rest[first..]
                .find(['{', '}'])
                .map_or(rest.len(), |end| end + first);
            pieces.push(Piece::Literal(&rest[..end]));
            rest = &rest[end..];
        }
    }
    pieces
}

/// The names of a route's captures, in order.
fn captures(path: &str) -> Vec<&str> {
    pieces(path)
        .into_iter()
        .filter_map(|piece| match piece {
            Piece::Capture(name) => Some(name),
            Piece::Literal(_) => None,
        })
        .collect()
}

/// A route's path as an OpenAPI path template: a wildcard `{*rest}` is
/// `{rest}`, and a literal brace, `{{` or `}}`, is percent-encoded, as a
/// brace in a template is a parameter's.
fn template(path: &str) -> String {
    pieces(path)
        .into_iter()
        .map(|piece| match piece {
            Piece::Capture(name) => format!("{{{name}}}"),
            Piece::Literal(text) => text.replace('{', "%7B").replace('}', "%7D"),
        })
        .collect()
}

/// Merges the parameters with the same location and name, such as from a
/// handler reading `Query<T>` twice: one parameter, required if either is,
/// of both schemas, as a value must pass both extractors; a plain string's
/// adds nothing, as any value reads as one.
fn dedupe_parameters(operation: &mut Operation) {
    let mut merged: Vec<ReferenceOr<Parameter>> = Vec::new();
    for parameter in std::mem::take(&mut operation.parameters) {
        let ReferenceOr::Item(parameter) = parameter else {
            merged.push(parameter);
            continue;
        };
        let same = merged.iter_mut().find_map(|seen| match seen {
            ReferenceOr::Item(seen)
                if location(seen) == location(&parameter)
                    && seen.parameter_data_ref().name == parameter.parameter_data_ref().name =>
            {
                Some(seen)
            }
            _ => None,
        });
        match same {
            Some(seen) => merge_parameter(seen, &parameter),
            None => merged.push(ReferenceOr::Item(parameter)),
        }
    }
    operation.parameters = merged;
}

/// Where a parameter is.
fn location(parameter: &Parameter) -> &'static str {
    match parameter {
        Parameter::Query { .. } => "query",
        Parameter::Header { .. } => "header",
        Parameter::Path { .. } => "path",
        Parameter::Cookie { .. } => "cookie",
    }
}

/// Merges `other` into `parameter`, of the same location and name.
fn merge_parameter(parameter: &mut Parameter, other: &Parameter) {
    let other = other.parameter_data_ref();
    let data = parameter.parameter_data_mut();
    data.required |= other.required;
    if let (ParameterSchemaOrContent::Schema(schema), ParameterSchemaOrContent::Schema(other)) =
        (&mut data.format, &other.format)
        && schema.json_schema != other.json_schema
    {
        let merged = both(schema.json_schema.as_value(), other.json_schema.as_value());
        if let Ok(merged) = schemars::Schema::try_from(merged) {
            schema.json_schema = merged;
        }
    }
}

/// The schema of a parameter two extractors read, which must pass both.
///
/// A parameter is text, which any string reads as is: a plain string adds
/// nothing to the other schema, as an integer's `3` reads both as `"3"` and
/// `3`.
pub(crate) fn both(schema: &serde_json::Value, other: &serde_json::Value) -> serde_json::Value {
    let text = serde_json::json!({"type": "string"});
    if schema == other || *other == text {
        schema.clone()
    } else if *schema == text {
        other.clone()
    } else {
        serde_json::json!({"allOf": [schema, other]})
    }
}

/// The extension where a `Path<T>` whose values have no names, a scalar, a
/// tuple, a list or a map, leaves their schemas until the path names them:
/// in order, or `{"each": schema}` for one schema for every value.
pub(crate) const PATH_SCHEMAS: &str = "x-twite-path-schemas";

/// The extension where each `Path<T>` object with other properties leaves
/// their schema, `{"names": [..], "schema": ..}`, for the captures its
/// fields, `names`, do not name, until the path names them.
pub(crate) const PATH_OTHER: &str = "x-twite-path-other";

/// An entry of [`PATH_OTHER`].
#[derive(serde::Deserialize)]
struct Other {
    /// The object's fields.
    names: Vec<String>,
    /// The schema of its other properties.
    schema: serde_json::Value,
}

/// The extension naming the captures [`PATH_SCHEMAS`] does not cover, such
/// as a task route's `task_id`, which its endpoint's `Path<T>` never reads.
pub(crate) const PATH_NOT_UNNAMED: &str = "x-twite-path-not-unnamed";

/// The extension naming a task route's capture of the task's id, the last of
/// its name in the path: renamed if the path also captures that name before
/// it, as a prefix the endpoint is nested under can.
pub(crate) const PATH_TASK_ID: &str = "x-twite-task-id";

/// `path`, a route's, with the task's id, if it is a task route's, named
/// apart from the other captures, its parameter too: the first of
/// `task_id_2`, ... the path does not capture. The routes read the id by
/// its place, not its name.
fn rename_task_id(path: &str, operation: &mut Operation) -> String {
    let Some(serde_json::Value::String(name)) = operation.extensions.shift_remove(PATH_TASK_ID)
    else {
        return path.to_owned();
    };
    let captures = captures(path);
    if captures.iter().filter(|capture| **capture == name).count() < 2 {
        return path.to_owned();
    }
    let mut fresh = format!("{name}_2");
    let mut number = 3;
    while captures.contains(&fresh.as_str()) {
        fresh = format!("{name}_{number}");
        number += 1;
    }
    // The task's id is the last capture of its name: after its endpoint's.
    let placeholder = format!("{{{name}}}");
    let Some(at) = path.rfind(&placeholder) else {
        return path.to_owned();
    };
    let renamed = format!(
        "{}{{{fresh}}}{}",
        &path[..at],
        &path[at + placeholder.len()..]
    );
    // Its parameter is the last of the name too, after the endpoint's own.
    if let Some(ReferenceOr::Item(Parameter::Path { parameter_data, .. })) =
        operation.parameters.iter_mut().rev().find(|parameter| {
            matches!(parameter, ReferenceOr::Item(Parameter::Path { parameter_data, .. })
                if parameter_data.name == name)
        })
    {
        parameter_data.name.clone_from(&fresh);
    }
    if let Some(serde_json::Value::Array(names)) = operation.extensions.get_mut(PATH_NOT_UNNAMED) {
        for not in names.iter_mut().rev() {
            if *not == name.as_str() {
                *not = serde_json::Value::String(fresh);
                break;
            }
        }
    }
    renamed
}

/// Makes every capture of `path`, a route's, a required path parameter, and
/// removes the path parameters it does not capture; adding the ones
/// the operation does not document, as strings. Each must pass the schema
/// a scalar or tuple `Path<T>` left for it in [`PATH_SCHEMAS`], in order,
/// and the one of the other properties of each object that does not name
/// it, in [`PATH_OTHER`]. OpenAPI requires every path parameter, and
/// requires it.
fn add_path_parameters(path: &str, operation: &mut Operation) {
    let (mut schemas, each) = match operation.extensions.shift_remove(PATH_SCHEMAS) {
        Some(serde_json::Value::Array(schemas)) => (schemas.into_iter(), None),
        Some(serde_json::Value::Object(mut each)) => (Vec::new().into_iter(), each.remove("each")),
        _ => (Vec::new().into_iter(), None),
    };
    let others: Vec<Other> = operation
        .extensions
        .shift_remove(PATH_OTHER)
        .and_then(|others| serde_json::from_value(others).ok())
        .unwrap_or_default();
    let not_unnamed: Vec<String> = operation
        .extensions
        .shift_remove(PATH_NOT_UNNAMED)
        .and_then(|names| serde_json::from_value(names).ok())
        .unwrap_or_default();
    let names = captures(path);
    // A `Path<T>` struct's fields the path does not capture, such as an
    // optional one, are not parameters: OpenAPI requires a placeholder.
    operation.parameters.retain(|parameter| match parameter {
        ReferenceOr::Item(Parameter::Path { parameter_data, .. }) => {
            names.contains(&parameter_data.name.as_str())
        }
        _ => true,
    });
    for name in names {
        // Every capture has its place in a tuple's schemas, documented by
        // another extractor or not; an object's other properties are the
        // captures it does not name. Neither reads one the endpoint does not.
        let read = !not_unnamed.iter().any(|not| not == name);
        let unnamed = read.then(|| schemas.next().or_else(|| each.clone()));
        let others = others
            .iter()
            .filter(|other| read && !other.names.iter().any(|named| named == name))
            .map(|other| other.schema.clone());
        let unnamed = unnamed
            .flatten()
            .into_iter()
            .chain(others)
            .reduce(|schema, other| both(&schema, &other));
        let mut documented = false;
        for parameter in &mut operation.parameters {
            if let ReferenceOr::Item(Parameter::Path { parameter_data, .. }) = parameter
                && parameter_data.name == name
            {
                // A field with `#[serde(default)]` is not required in its
                // schema, but a path parameter always is.
                parameter_data.required = true;
                documented = true;
                // Another `Path<T>` reads the capture without its name: it
                // must pass both.
                if let (Some(unnamed), ParameterSchemaOrContent::Schema(schema)) =
                    (&unnamed, &mut parameter_data.format)
                    && let Ok(merged) =
                        schemars::Schema::try_from(both(schema.json_schema.as_value(), unnamed))
                {
                    schema.json_schema = merged;
                }
            }
        }
        if documented {
            continue;
        }
        let schema = unnamed
            .and_then(|schema| schemars::Schema::try_from(schema).ok())
            .unwrap_or_else(|| schemars::json_schema!({"type": "string"}));
        operation
            .parameters
            .push(ReferenceOr::Item(Parameter::Path {
                parameter_data: ParameterData {
                    name: name.to_owned(),
                    description: None,
                    required: true,
                    deprecated: None,
                    format: ParameterSchemaOrContent::Schema(SchemaObject {
                        json_schema: schema,
                        example: None,
                        external_docs: None,
                    }),
                    example: None,
                    examples: std::iter::empty().collect(),
                    explode: None,
                    extensions: std::iter::empty().collect(),
                },
                style: spec::PathStyle::Simple,
            }));
    }
}

/// The page to browse the document at `url`, of the enabled UI feature: if
/// several are, as in builds with every feature, the first of Scalar, Swagger
/// UI and `ReDoc`.
#[cfg(feature = "scalar")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature of the `page` without a UI feature"
)]
fn page(url: &str, title: &str) -> Option<String> {
    Some(aide::scalar::Scalar::new(url).with_title(title).html())
}

/// See the `scalar` one.
#[cfg(all(feature = "swagger", not(feature = "scalar")))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature of the `page` without a UI feature"
)]
fn page(url: &str, title: &str) -> Option<String> {
    Some(aide::swagger::Swagger::new(url).with_title(title).html())
}

/// See the `scalar` one.
#[cfg(all(feature = "redoc", not(any(feature = "scalar", feature = "swagger"))))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature of the `page` without a UI feature"
)]
fn page(url: &str, title: &str) -> Option<String> {
    Some(aide::redoc::Redoc::new(url).with_title(title).html())
}

/// No page without a UI feature.
#[cfg(not(any(feature = "scalar", feature = "swagger", feature = "redoc")))]
fn page(_: &str, _: &str) -> Option<String> {
    None
}

/// The URL of `to` relative to the page at `from`, both absolute paths:
/// `openapi.json` from `/docs`, `../openapi.json` from `/v1/docs`.
fn relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.trim_start_matches('/').split('/').collect();
    let directories = &from[..from.len() - 1];
    let to: Vec<&str> = to.trim_start_matches('/').split('/').collect();
    // Directories alone: `/spec` from `/spec/ui` is the file `spec`, up one.
    let common = directories
        .iter()
        .zip(&to[..to.len() - 1])
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<&str> = vec![".."; directories.len() - common];
    parts.extend(&to[common..]);
    match parts.join("/") {
        // The page's own directory, such as `/` from `/docs`.
        relative if relative.is_empty() => "./".to_owned(),
        // A first segment with a colon would read as a scheme, as `api:` in
        // `api:v1`.
        relative
            if relative
                .split('/')
                .next()
                .is_some_and(|first| first.contains(':')) =>
        {
            format!("./{relative}")
        }
        relative => relative,
    }
}

/// `url` for a JavaScript string in a page's script, as the pages put it:
/// what would end the string, or the script, escaped, its value the same.
fn in_script(url: &str) -> String {
    url.chars()
        .map(|character| match character {
            '\'' | '"' | '\\' | '<' | '>' | '&' => format!("\\u{:04X}", u32::from(character)),
            character => character.to_string(),
        })
        .collect()
}

/// Adds error responses with these statuses and descriptions, merged with
/// the ones the operation has, such as a handler's own body for the status.
pub(crate) fn add_errors(ctx: &mut GenContext, operation: &mut Operation, errors: &[(u16, &str)]) {
    for &(status, description) in errors {
        let response = error_response(ctx, description);
        merge_response(operation, Some(spec::StatusCode::Code(status)), response);
    }
}

/// An operation id from its method and path: `post_users_user_id_summarize`
/// for `POST /users/{user_id}/summarize`.
fn operation_id(method: &str, path: &str) -> String {
    let path: String = path
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if path.is_empty() {
        method.to_owned()
    } else {
        format!("{method}_{path}")
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::Response;
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    use super::{OpenApi, in_script, operation_id, relative};
    use crate::batch::{Batch, batch};
    use crate::endpoint::EndpointExt as _;
    use crate::extract::{Json, Path, Query, Text as Plain};
    use crate::task::{Tasks, task};
    use crate::{Router, testing};

    /// A text to embed.
    #[derive(Deserialize, JsonSchema)]
    struct Text {
        text: String,
    }

    /// An embedding.
    #[derive(Serialize, JsonSchema)]
    struct Embedding {
        vector: Vec<f32>,
    }

    #[derive(Deserialize, JsonSchema)]
    struct User {
        user: String,
    }

    #[derive(Deserialize, JsonSchema)]
    struct Page {
        page: Option<u32>,
    }

    async fn embed(Json(text): Json<Text>) -> Json<Embedding> {
        Json(Embedding {
            vector: vec![0.5; text.text.len()],
        })
    }

    async fn greet(Path(user): Path<User>, Query(page): Query<Page>) -> twite_core::Result<Plain> {
        Ok(format!("{} {:?}", user.user, page.page).into())
    }

    async fn item(Path(id): Path<u32>, _: Tasks) -> Plain {
        id.to_string().into()
    }

    #[derive(Deserialize, JsonSchema)]
    struct Rest {
        rest: String,
    }

    async fn file(Path(rest): Path<Rest>) -> Plain {
        rest.rest.into()
    }

    #[derive(Deserialize, JsonSchema)]
    struct Defaulted {
        #[serde(default)]
        page: u32,
    }

    async fn page(Path(page): Path<Defaulted>) -> Plain {
        page.page.to_string().into()
    }

    /// A pair, which is a tuple.
    #[derive(Deserialize, JsonSchema)]
    struct Pair {
        pair: (u32, String),
    }

    async fn check(Json(pair): Json<Pair>) -> twite_core::Result<Plain> {
        if pair.pair.0 == 0 {
            return Err(twite_core::Error::invalid_input("not positive"));
        }
        Ok(Plain(pair.pair.1))
    }

    async fn pair(Path((number, name)): Path<(u32, String)>) -> Plain {
        format!("{number} {name}").into()
    }

    async fn listed(Path(values): Path<Vec<u32>>) -> Plain {
        format!("{values:?}").into()
    }

    async fn mapped(Path(values): Path<std::collections::HashMap<String, u32>>) -> Plain {
        format!("{}", values.len()).into()
    }

    /// A key that is either of two shapes.
    #[derive(Deserialize, JsonSchema)]
    #[serde(untagged)]
    enum Key {
        Id { id: String },
        Name { name: String },
    }

    /// A lookup whose fields are a flattened enum's.
    #[derive(Deserialize, JsonSchema)]
    struct Lookup {
        #[serde(flatten)]
        key: Key,
    }

    async fn lookup(Path(lookup): Path<Lookup>) -> Plain {
        match lookup.key {
            Key::Id { id } => id.into(),
            Key::Name { name } => name.into(),
        }
    }

    async fn job(Path(id): Path<u32>) -> Plain {
        id.to_string().into()
    }

    async fn count() -> twite_core::Result<crate::response::ndjson::Ndjson<u32>> {
        let items = futures_util::stream::iter([Ok::<_, twite_core::Error>(1)]);
        crate::response::ndjson::Ndjson::new(items).await
    }

    async fn lengths(Batch(texts): Batch<Json<String>>) -> Batch<Json<usize>> {
        texts.iter().map(|Json(text)| Json(text.len())).collect()
    }

    /// The document of an application with every kind of endpoint.
    async fn document() -> Value {
        let users = Router::new().route("/{user}/greet", greet);
        let app: axum::Router = Router::new()
            .route("/embed", embed.summary("Embeds a text").tag("text"))
            .route("/lengths", batch(lengths))
            .route("/summarize", task(embed))
            .route("/items/{id}", item)
            .route("/text-to-speech", embed)
            .route("/text_to_speech", embed)
            .route("/text_to_speech_2", embed)
            .route("/files/{*rest}", file)
            .route("/pages/{page}", page)
            .route("/check", check)
            .route("/pairs/{number}/{name}", pair)
            .route("/lookup/{id}", lookup)
            .route("/listed/{a}/{b}", listed)
            .route("/mapped/{c}/{d}", mapped)
            .route("/jobs/{id}", task(job))
            .route("/runs/{run}", task(listed))
            .route("/count", count)
            .nest("/users", users)
            .openapi(OpenApi::new("embedder", "1.0.0").description("Embeds texts."))
            .into();
        let reply = testing::get(&app, "/openapi.json").await;
        assert_eq!(reply.status, StatusCode::OK);
        reply.body
    }

    #[tokio::test]
    async fn the_server_is_the_applications_root_relative_to_the_document() {
        let served = |path: &'static str| async move {
            let app: axum::Router = Router::new()
                .openapi(OpenApi::new("root", "1.0.0").path(path))
                .into();
            testing::get(&app, path).await.body["servers"][0]["url"].clone()
        };
        assert_eq!(served("/openapi.json").await, ".");
        assert_eq!(served("/v1/openapi.json").await, "..");
    }

    #[test]
    #[should_panic(
        expected = "the routes `/status/{{name}}` and `/status/%7Bname%7D` are both \
                    `POST /status/%7Bname%7D` in the API document"
    )]
    fn two_routes_at_one_document_path_are_refused() {
        async fn empty() {}

        let _: axum::Router = Router::new()
            .route("/status/{{name}}", empty)
            .route("/status/%7Bname%7D", empty)
            .openapi(OpenApi::new("paths", "1.0.0"))
            .into();
    }

    #[tokio::test]
    async fn an_enum_in_a_path_documents_its_values() {
        /// How to run.
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        enum Mode {
            /// Quickly.
            Fast,
            /// Carefully.
            Slow,
        }

        async fn run(_: Path<Mode>) {}

        let app: axum::Router = Router::new()
            .route("/run/{mode}", run)
            .openapi(OpenApi::new("enums", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;

        // The variants, not any string.
        let mode = &document["paths"]["/run/{mode}"]["post"]["parameters"][0];
        let reference = mode["schema"]["$ref"].as_str().unwrap();
        let name = reference.rsplit('/').next().unwrap();
        assert!(
            document["components"]["schemas"][name]["oneOf"].is_array(),
            "{document}"
        );
    }

    #[tokio::test]
    async fn a_query_documents_a_flattened_enums_fields() {
        /// What to search by.
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        #[serde(tag = "by")]
        #[expect(dead_code, reason = "only its schema is read")]
        enum Filter {
            Name { name: String },
            Id { id: u32 },
        }

        #[derive(serde::Deserialize, schemars::JsonSchema)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Search {
            limit: Option<u32>,
            #[serde(flatten)]
            filter: Filter,
        }

        async fn search(_: Query<Search>) {}

        let app: axum::Router = Router::new()
            .route("/search", search)
            .openapi(OpenApi::new("enums", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;

        // Every field a query carries: the tag always, a variant's not.
        let parameters = &document["paths"]["/search"]["post"]["parameters"];
        let mut fields: Vec<(&str, bool)> = parameters
            .as_array()
            .unwrap()
            .iter()
            .filter(|parameter| parameter["in"] == "query")
            .map(|parameter| {
                let name = parameter["name"].as_str().unwrap();
                (name, parameter["required"] == true)
            })
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                ("by", true),
                ("id", false),
                ("limit", false),
                ("name", false)
            ]
        );
        let by = parameters
            .as_array()
            .unwrap()
            .iter()
            .find(|parameter| parameter["name"] == "by")
            .unwrap();
        assert_eq!(
            by["schema"]["anyOf"].as_array().map(Vec::len),
            Some(2),
            "{by}"
        );
    }

    #[tokio::test]
    async fn a_path_documents_a_flattened_enums_fields() {
        /// What to find by.
        #[derive(serde::Deserialize, schemars::JsonSchema)]
        #[serde(tag = "by")]
        enum Filter {
            Name { name: String },
            Alias { name: String },
        }

        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct Find {
            #[serde(flatten)]
            filter: Filter,
        }

        async fn find(Path(find): Path<Find>) -> Plain {
            match find.filter {
                Filter::Name { name } | Filter::Alias { name } => name.into(),
            }
        }

        let app: axum::Router = Router::new()
            .route("/find/{by}/{name}", find)
            .openapi(OpenApi::new("find", "1.0.0"))
            .into();
        let reply = testing::send(
            &app,
            testing::request(axum::http::Method::POST, "/find/Alias/ada", None),
        )
        .await;
        assert_eq!(reply.body, "ada");
        let document = testing::get(&app, "/openapi.json").await.body;
        let parameters = &document["paths"]["/find/{by}/{name}"]["post"]["parameters"];
        // The tag's variants, not any string.
        assert_eq!(parameters[0]["name"], "by");
        assert_eq!(
            parameters[0]["schema"]["anyOf"].as_array().map(Vec::len),
            Some(2),
            "{parameters}"
        );
        assert_eq!(parameters[1]["name"], "name");
        assert_eq!(parameters[1]["schema"]["type"], "string");
    }

    #[tokio::test]
    async fn a_query_field_its_object_requires_is_required() {
        /// Requires `name`, which a schema it composes has.
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Named {
            name: String,
        }

        impl JsonSchema for Named {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Named".into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "object",
                    "required": ["name"],
                    "allOf": [{"properties": {"name": {"type": "string"}}}],
                })
            }
        }

        async fn named(_: Query<Named>) {}

        let app: axum::Router = Router::new()
            .route("/named", named)
            .openapi(OpenApi::new("named", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let name = &document["paths"]["/named"]["post"]["parameters"][0];
        assert_eq!(name["name"], "name");
        assert_eq!(name["required"], true, "{name}");
    }

    #[tokio::test]
    async fn a_query_field_a_sibling_schema_requires_is_required() {
        /// `name`, in one schema it composes, required by another.
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Split {
            name: String,
        }

        impl JsonSchema for Split {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Split".into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "allOf": [
                        {"type": "object", "properties": {"name": {"type": "string"}}},
                        {"required": ["name"]},
                    ],
                })
            }
        }

        async fn split(_: Query<Split>) {}

        let app: axum::Router = Router::new()
            .route("/split", split)
            .openapi(OpenApi::new("split", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let name = &document["paths"]["/split"]["post"]["parameters"][0];
        assert_eq!(name["name"], "name");
        assert_eq!(name["required"], true, "{name}");
    }

    #[tokio::test]
    async fn a_query_field_required_beside_a_reference_is_required() {
        /// What `Named` refers to, where `name` is optional.
        #[derive(JsonSchema)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Base {
            name: Option<String>,
        }

        /// `Base`, which requires `name` beside its reference.
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Named {
            name: String,
        }

        impl JsonSchema for Named {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Named".into()
            }

            fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                let mut base = generator.subschema_for::<Base>();
                base.insert("required".to_owned(), serde_json::json!(["name"]));
                schemars::json_schema!({"allOf": [base]})
            }
        }

        async fn named(_: Query<Named>) {}

        let app: axum::Router = Router::new()
            .route("/named", named)
            .openapi(OpenApi::new("named", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let name = &document["paths"]["/named"]["post"]["parameters"][0];
        assert_eq!(name["name"], "name", "{document}");
        assert_eq!(name["required"], true, "{name}");
    }

    #[tokio::test]
    async fn a_path_object_with_other_properties_keeps_its_fields_schemas() {
        /// `id`, and any other capture, as a string.
        #[derive(serde::Deserialize)]
        struct Tagged {
            id: u32,
            #[serde(flatten)]
            rest: std::collections::HashMap<String, String>,
        }

        impl JsonSchema for Tagged {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Tagged".into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "object",
                    "properties": {"id": {"type": "integer"}},
                    "required": ["id"],
                    "additionalProperties": {"type": "string"},
                })
            }
        }

        async fn tagged(Path(tagged): Path<Tagged>) -> Plain {
            format!("{} {}", tagged.id, tagged.rest["tag"]).into()
        }

        async fn map(_: Path<std::collections::HashMap<String, u32>>) {}

        let app: axum::Router = Router::new()
            .route("/items/{id}/{tag}", tagged)
            .openapi(OpenApi::new("tagged", "1.0.0"))
            .into();
        assert_eq!(testing::post(&app, "/items/7/red", "").await.body, "7 red");
        let document = testing::get(&app, "/openapi.json").await.body;
        let parameters = &document["paths"]["/items/{id}/{tag}"]["post"]["parameters"];
        let schema = |name: &str| {
            parameters
                .as_array()
                .unwrap()
                .iter()
                .find(|parameter| parameter["name"] == name)
                .map(|parameter| parameter["schema"]["type"].clone())
        };
        assert_eq!(schema("id"), Some("integer".into()), "{parameters}");
        assert_eq!(schema("tag"), Some("string".into()), "{parameters}");
        // A map, which has no fields, still gives every capture its values'.
        let app: axum::Router = Router::new()
            .route("/map/{a}", map)
            .openapi(OpenApi::new("map", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let a = &document["paths"]["/map/{a}"]["post"]["parameters"][0];
        assert_eq!(a["schema"]["type"], "integer", "{a}");
    }

    #[tokio::test]
    async fn a_path_objects_other_properties_constrain_captures_others_read() {
        /// `id`, and any other capture, `red` or `blue`.
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Tagged {
            id: u32,
            #[serde(flatten)]
            rest: std::collections::HashMap<String, String>,
        }

        impl JsonSchema for Tagged {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Tagged".into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "type": "object",
                    "properties": {"id": {"type": "integer"}},
                    "required": ["id"],
                    "additionalProperties": {"enum": ["red", "blue"]},
                })
            }
        }

        /// The tag, by name.
        #[derive(serde::Deserialize, JsonSchema)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Tag {
            tag: String,
        }

        async fn unnamed(_: Path<Tagged>, _: Path<(u32, String)>) {}

        async fn named(_: Path<Tagged>, _: Path<Tag>) {}

        let app: axum::Router = Router::new()
            .route("/unnamed/{id}/{tag}", unnamed)
            .route("/named/{id}/{tag}", named)
            .openapi(OpenApi::new("tagged", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        for path in ["/unnamed/{id}/{tag}", "/named/{id}/{tag}"] {
            let parameters = &document["paths"][path]["post"]["parameters"];
            let schema = |name: &str| {
                parameters
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|parameter| parameter["name"] == name)
                    .map(|parameter| parameter["schema"].clone())
            };
            let tag = serde_json::json!({"enum": ["red", "blue"]});
            assert_eq!(schema("tag"), Some(tag), "{path}: {parameters}");
            // Not `id`, which the object names.
            let id = schema("id").unwrap().to_string();
            assert!(
                id.contains("integer") && !id.contains("red"),
                "{path}: {id}"
            );
        }
    }

    #[tokio::test]
    async fn a_path_object_within_nested_compositions_names_its_fields() {
        /// An object two `allOf` deep.
        #[derive(serde::Deserialize)]
        struct Filter {
            id: u32,
        }

        impl JsonSchema for Filter {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Filter".into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                schemars::json_schema!({
                    "allOf": [{"allOf": [{
                        "type": "object",
                        "properties": {"id": {"type": "integer"}},
                        "required": ["id"],
                    }]}],
                })
            }
        }

        async fn filter(Path(filter): Path<Filter>) -> Plain {
            filter.id.to_string().into()
        }

        let app: axum::Router = Router::new()
            .route("/filter/{id}", filter)
            .openapi(OpenApi::new("filter", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let id = &document["paths"]["/filter/{id}"]["post"]["parameters"][0];
        assert_eq!(id["name"], "id", "{document}");
        assert_eq!(id["schema"]["type"], "integer", "{id}");
        assert_eq!(testing::post(&app, "/filter/7", "").await.body, 7);
    }

    #[tokio::test]
    async fn a_schema_composing_itself_documents_its_fields_once() {
        /// A schema whose `anyOf` refers to itself.
        #[derive(serde::Deserialize)]
        #[expect(dead_code, reason = "only its schema is read")]
        struct Cycle {
            name: String,
        }

        impl JsonSchema for Cycle {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                "Cycle".into()
            }

            fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                let this = generator.subschema_for::<Self>();
                schemars::json_schema!({
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"],
                    "anyOf": [this, {"type": "object"}],
                })
            }
        }

        async fn cycle(_: Query<Cycle>) {}

        let app: axum::Router = Router::new()
            .route("/cycle", cycle)
            .openapi(OpenApi::new("cycle", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let parameters = document["paths"]["/cycle"]["post"]["parameters"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("{document}"));
        let names: Vec<&str> = parameters
            .iter()
            .map(|parameter| parameter["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["name"]);
    }

    #[tokio::test]
    async fn a_task_id_takes_a_name_its_nesting_does_not_capture() {
        async fn job(Path(tenant): Path<u32>) -> Plain {
            tenant.to_string().into()
        }

        let app: axum::Router = Router::new()
            .nest(
                "/tenants/{task_id}",
                Router::new().route("/jobs", task(job)),
            )
            .tasks(Tasks::new())
            .openapi(OpenApi::new("jobs", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let paths: Vec<&String> = document["paths"].as_object().unwrap().keys().collect();
        let status = "/tenants/{task_id}/jobs/tasks/{task_id_2}";
        assert!(paths.iter().any(|path| *path == status), "{paths:?}");
        let types: Vec<(&str, &str)> = document["paths"][status]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|parameter| parameter["in"] == "path")
            .map(|parameter| {
                let name = parameter["name"].as_str().unwrap();
                (name, parameter["schema"]["type"].as_str().unwrap_or("?"))
            })
            .collect();
        assert_eq!(types, [("task_id_2", "string"), ("task_id", "integer")]);

        // The routes read the id by its place.
        let reply = testing::post(&app, "/tenants/7/jobs", "").await;
        assert_eq!(reply.status, StatusCode::ACCEPTED, "{:?}", reply.body);
        let location = reply.headers[axum::http::header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let reply = testing::get(&app, &format!("{location}/result")).await;
        assert_eq!(reply.body, 7);
    }

    #[tokio::test]
    async fn a_task_id_takes_a_name_its_endpoint_does_not_capture() {
        async fn job(Path(id): Path<u32>) -> Plain {
            id.to_string().into()
        }

        let app: axum::Router = Router::new()
            .route("/jobs/{task_id}", task(job))
            .tasks(Tasks::new())
            .openapi(OpenApi::new("jobs", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let parameters =
            &document["paths"]["/jobs/{task_id}/tasks/{task_id_2}"]["get"]["parameters"];
        let types: Vec<(&str, &str)> = parameters
            .as_array()
            .unwrap_or_else(|| panic!("{document}"))
            .iter()
            .filter(|parameter| parameter["in"] == "path")
            .map(|parameter| {
                let name = parameter["name"].as_str().unwrap();
                (name, parameter["schema"]["type"].as_str().unwrap_or("?"))
            })
            .collect();
        assert_eq!(types, [("task_id_2", "string"), ("task_id", "integer")]);

        // The routes read the id by its place.
        let reply = testing::send(
            &app,
            testing::request(axum::http::Method::POST, "/jobs/7", None),
        )
        .await;
        let task = reply.headers[axum::http::header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(testing::get(&app, &task).await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn path_parameters_follow_the_routes_captures() {
        #[derive(Deserialize, JsonSchema)]
        struct Item {
            id: u32,
            #[expect(dead_code, reason = "only its documentation is tested")]
            extra: Option<String>,
        }

        #[derive(Deserialize, JsonSchema)]
        struct First {
            a: u32,
        }

        #[derive(Deserialize, JsonSchema)]
        struct Page {
            #[expect(dead_code, reason = "only its documentation is tested")]
            page: u32,
        }

        async fn status() {}
        async fn item(Path(item): Path<Item>) -> Json<u32> {
            Json(item.id)
        }
        async fn both(Path(first): Path<First>, Path((_, flag)): Path<(u32, bool)>) -> Json<bool> {
            Json(first.a > 0 && flag)
        }
        #[derive(Deserialize, JsonSchema)]
        struct PageText {
            #[expect(dead_code, reason = "only its documentation is tested")]
            page: String,
        }

        async fn twice(_: Query<Page>, _: Query<Page>) {}
        async fn conflicting(_: Query<PageText>, _: Query<Page>) {}
        async fn scalars(_: Path<u64>, _: Path<String>) {}
        async fn exclusive(_: Path<u64>, _: Path<bool>) {}
        #[derive(Deserialize, JsonSchema)]
        struct Named {
            #[expect(dead_code, reason = "only its documentation is tested")]
            id: String,
        }
        async fn named(_: Path<Named>, _: Path<u32>) {}

        let app: axum::Router = Router::new()
            .route("/status/{{name}}", status)
            .route("/items/{id}", item)
            .route("/both/{a}/{b}", both)
            .route("/twice", twice)
            .route("/conflicting", conflicting)
            .route("/scalars/{id}", scalars)
            .route("/exclusive/{id}", exclusive)
            .route("/named/{id}", named)
            .route("/caf{{é}}", status)
            .openapi(OpenApi::new("paths", "1.0.0"))
            .into();
        let document = testing::get(&app, "/openapi.json").await.body;
        let parameters = |path: &str| -> Vec<(String, Value)> {
            document["paths"][path]["post"]["parameters"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|parameter| {
                    let name = parameter["name"].as_str().unwrap().to_owned();
                    (name, parameter["schema"]["type"].clone())
                })
                .collect()
        };

        // Literal braces are no parameter, and are encoded in the template.
        assert!(
            document["paths"]["/status/%7Bname%7D"].is_object(),
            "{document}"
        );
        assert_eq!(parameters("/status/%7Bname%7D"), []);
        // A field the path does not capture is no path parameter.
        assert_eq!(
            parameters("/items/{id}"),
            [("id".to_owned(), "integer".into())]
        );
        // The tuple's second value is `b`'s, though the struct documents `a`.
        let both = parameters("/both/{a}/{b}");
        assert!(
            both.contains(&("b".to_owned(), "boolean".into())),
            "{both:?}"
        );
        // A literal brace before a character of several bytes.
        assert!(document["paths"]["/caf%7Bé%7D"].is_object(), "{document}");
        // A parameter two extractors read must pass both: any value passes
        // a plain string's, so the integer's is the schema.
        assert_eq!(
            parameters("/conflicting"),
            [("page".to_owned(), "integer".into())]
        );
        // So it is for two scalar `Path`s of the same capture.
        assert_eq!(
            parameters("/scalars/{id}"),
            [("id".to_owned(), "integer".into())]
        );
        let exclusive = &document["paths"]["/exclusive/{id}"]["post"]["parameters"][0];
        let all_of = exclusive["schema"]["allOf"].as_array().unwrap();
        let types: Vec<&Value> = all_of.iter().map(|schema| &schema["type"]).collect();
        assert_eq!(types, ["integer", "boolean"], "{exclusive}");
        // And for a named and an unnamed one.
        assert_eq!(
            parameters("/named/{id}"),
            [("id".to_owned(), "integer".into())]
        );
        // A query read twice is one parameter.
        assert_eq!(
            parameters("/twice"),
            [("page".to_owned(), "integer".into())]
        );
    }

    /// Every `$ref` in the document, which must name one of its schemas.
    fn references(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::Object(object) => {
                if let Some(Value::String(reference)) = object.get("$ref") {
                    found.push(reference.clone());
                }
                object.values().for_each(|value| references(value, found));
            }
            Value::Array(items) => items.iter().for_each(|value| references(value, found)),
            _ => {}
        }
    }

    #[tokio::test]
    async fn endpoints_are_documented_from_their_types() {
        let document = document().await;
        assert_eq!(document["info"]["title"], "embedder");
        assert_eq!(document["info"]["description"], "Embeds texts.");

        let embed = &document["paths"]["/embed"]["post"];
        assert_eq!(embed["summary"], "Embeds a text");
        assert_eq!(embed["tags"][0], "text");
        assert_eq!(embed["operationId"], "post_embed");
        assert_eq!(
            embed["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Text"
        );
        assert_eq!(
            embed["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Embedding"
        );
        for status in ["400", "413", "415", "422", "503", "504"] {
            assert_eq!(
                embed["responses"][status]["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/Error",
                "{status}"
            );
        }

        // Every parameter in a path is documented, as OpenAPI requires.
        for (path, item) in document["paths"].as_object().unwrap() {
            let mut expected: Vec<&str> = path
                .split('{')
                .skip(1)
                .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
                .collect();
            expected.sort_unstable();
            for (method, operation) in item.as_object().unwrap() {
                let mut documented: Vec<&str> = operation["parameters"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .filter(|parameter| parameter["in"] == "path")
                    .map(|parameter| parameter["name"].as_str().unwrap())
                    .collect();
                documented.sort_unstable();
                assert_eq!(documented, expected, "{method} {path}");
            }
        }

        let mut found = Vec::new();
        references(&document, &mut found);
        for reference in found {
            let name = reference.trim_start_matches("#/components/schemas/");
            assert!(
                document["components"]["schemas"].get(name).is_some(),
                "{reference} names no schema"
            );
        }
    }

    #[tokio::test]
    async fn parameters_batches_and_nested_routers_are_documented() {
        let document = document().await;

        let greet = &document["paths"]["/users/{user}/greet"]["post"];
        let parameters: Vec<(&str, &str)> = greet["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|parameter| {
                (
                    parameter["in"].as_str().unwrap(),
                    parameter["name"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(parameters, [("path", "user"), ("query", "page")]);
        assert!(
            greet["responses"]["default"].is_object(),
            "the error of its `Result`"
        );

        let lengths = &document["paths"]["/lengths"]["post"];
        assert_eq!(
            lengths["requestBody"]["content"]["application/json"]["schema"]["type"], "string",
            "one item's request"
        );
        assert_eq!(
            lengths["responses"]["200"]["content"]["application/json"]["schema"]["type"],
            "integer"
        );
        assert_eq!(
            lengths["responses"]["default"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Error",
            "a batch failing as a whole"
        );
    }

    /// Whether a task's result route documents an internal error.
    fn task_result_has_internal_error(document: &Value) -> bool {
        document["paths"]["/summarize/tasks/{task_id}/result"]["get"]["responses"]["500"]
            .is_object()
    }

    #[tokio::test]
    async fn task_endpoints_document_their_task_routes() {
        let document = document().await;

        // The handler's responses are the task's result: at once only with
        // `Prefer: wait=`.
        let submit = &document["paths"]["/summarize"]["post"];
        assert_eq!(
            submit["responses"]["202"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/TaskInfo"
        );
        let description = |status: &str| {
            submit["responses"][status]["description"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(description("200").starts_with("With `Prefer: wait=`"));
        let reused = description("422");
        assert!(reused.starts_with("With `Prefer: wait=`"), "{reused}");
        assert!(reused.ends_with("Or: The `Idempotency-Key` was used for another request."));
        // Only a canceled task is a conflict: a reused key is a `422`.
        let conflict = description("409");
        assert!(conflict.contains("canceled task"), "{conflict}");
        assert!(!conflict.contains("used for another"), "{conflict}");
        let headers: Vec<&str> = submit["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|parameter| parameter["in"] == "header")
            .map(|parameter| parameter["name"].as_str().unwrap())
            .collect();
        assert_eq!(headers, ["Prefer", "Idempotency-Key"]);
        assert!(
            task_result_has_internal_error(&document),
            "a result too large to keep"
        );
        assert!(
            document["paths"]["/embed"]["post"]["responses"]["500"].is_object(),
            "a reply that does not serialize"
        );
        assert!(
            submit["responses"]["413"].is_object(),
            "the body is read at once"
        );

        let task = &document["paths"]["/summarize/tasks/{task_id}"];
        assert!(
            task["get"]["responses"]["400"].is_object(),
            "an invalid `wait`"
        );
        assert_eq!(task["get"]["parameters"][0]["name"], "task_id");
        assert_eq!(task["get"]["parameters"][1]["name"], "wait");
        assert!(task["delete"]["responses"]["204"].is_object());
        assert!(
            task["delete"]["responses"]["409"].is_null(),
            "deleting an unfinished task cancels it"
        );
        assert!(task["get"]["responses"]["404"].is_object());

        let result = &document["paths"]["/summarize/tasks/{task_id}/result"]["get"];
        assert_eq!(
            result["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Embedding",
            "the endpoint's own response"
        );
        assert!(result["requestBody"].is_null());
        assert!(
            result["responses"]["422"].is_object(),
            "the handler's extractor"
        );
        for status in ["500", "503", "504"] {
            assert!(
                result["responses"][status].is_object(),
                "a task's own {status}"
            );
        }
        // The task's own errors, phrased for `Prefer: wait=`, not as a
        // result that finished in time.
        for status in ["500", "503", "504"] {
            let description = submit["responses"][status]["description"].as_str().unwrap();
            assert!(
                description.starts_with("With `Prefer: wait=`, a task"),
                "{description}"
            );
            assert!(
                !description.contains("if it finished in time"),
                "{description}"
            );
        }
        assert!(
            task["get"]["responses"]["503"].is_object(),
            "within the application's limits"
        );
        assert!(
            document["paths"]["/summarize/tasks/{task_id}/retry"]["post"]["responses"]["202"]
                .is_object()
        );
    }

    #[tokio::test]
    async fn the_document_is_outside_the_applications_limits() {
        let app: axum::Router = Router::new()
            .route("/embed", embed)
            .limits(crate::endpoint::Limits::new().max_concurrency(1))
            .openapi(OpenApi::new("embedder", "1.0.0").path("/api.json"))
            .into();

        assert_eq!(testing::get(&app, "/api.json").await.status, StatusCode::OK);
        assert_eq!(
            testing::get(&app, "/openapi.json").await.status,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn scalar_path_parameters_and_repeated_ids_are_documented() {
        let document = document().await;

        // A `Path<u32>` has no property names: the path's name is used, with
        // the value's schema.
        let item = &document["paths"]["/items/{id}"]["post"];
        assert_eq!(item["parameters"][0]["name"], "id");
        assert_eq!(item["parameters"][0]["in"], "path");
        assert_eq!(item["parameters"][0]["schema"]["type"], "integer");

        // A tuple's values, in the path's order.
        let pair = &document["paths"]["/pairs/{number}/{name}"]["post"]["parameters"];
        assert_eq!(pair[0]["name"], "number");
        assert_eq!(pair[0]["schema"]["type"], "integer");
        assert_eq!(pair[1]["name"], "name");
        assert_eq!(pair[1]["schema"]["type"], "string");

        // A list's or map's values all have one schema, whatever their names.
        for (path, names) in [
            ("/listed/{a}/{b}", ["a", "b"]),
            ("/mapped/{c}/{d}", ["c", "d"]),
        ] {
            let parameters = &document["paths"][path]["post"]["parameters"];
            for (index, name) in names.iter().enumerate() {
                assert_eq!(parameters[index]["name"], *name, "{path}");
                assert_eq!(parameters[index]["schema"]["type"], "integer", "{path}");
            }
        }

        // A flattened enum's fields, of their own schemas, not its whole
        // schema on one parameter.
        let lookup = &document["paths"]["/lookup/{id}"]["post"]["parameters"];
        assert_eq!(lookup[0]["name"], "id");
        assert_eq!(lookup[0]["schema"]["type"], "string");

        // A task's routes keep its endpoint's path values.
        let status = &document["paths"]["/jobs/{id}/tasks/{task_id}"]["get"]["parameters"];
        let id = status
            .as_array()
            .unwrap()
            .iter()
            .find(|parameter| parameter["name"] == "id")
            .unwrap();
        assert_eq!(id["schema"]["type"], "integer");
        // A list's schema is for the endpoint's values, not the task's id.
        let status = &document["paths"]["/runs/{run}/tasks/{task_id}"]["get"]["parameters"];
        let types: Vec<(&str, &str)> = status
            .as_array()
            .unwrap()
            .iter()
            .filter(|parameter| parameter["in"] == "path")
            .map(|parameter| {
                let name = parameter["name"].as_str().unwrap();
                (name, parameter["schema"]["type"].as_str().unwrap_or("?"))
            })
            .collect();
        assert_eq!(types, [("task_id", "string"), ("run", "integer")]);
        assert!(
            !serde_json::to_string(&document)
                .unwrap()
                .contains(super::PATH_SCHEMAS),
            "the extension does not leak"
        );

        assert_eq!(
            document["paths"]["/text-to-speech"]["post"]["operationId"],
            "post_text_to_speech"
        );
        assert_eq!(
            document["paths"]["/text_to_speech"]["post"]["operationId"],
            "post_text_to_speech_2"
        );
        assert_eq!(
            document["paths"]["/text_to_speech_2"]["post"]["operationId"],
            "post_text_to_speech_2_2"
        );

        // A wildcard is a plain template parameter, documented once.
        let file = &document["paths"]["/files/{rest}"]["post"];
        assert_eq!(file["parameters"].as_array().unwrap().len(), 1);
        assert_eq!(file["parameters"][0]["name"], "rest");

        // A path parameter is required, even from a defaulted field.
        assert_eq!(
            document["paths"]["/pages/{page}"]["post"]["parameters"][0]["required"],
            true
        );
    }

    #[tokio::test]
    async fn layers_added_after_apply_to_the_document() {
        let app: axum::Router = Router::new()
            .route("/embed", embed)
            .openapi(OpenApi::new("embedder", "1.0.0"))
            .layer(axum::middleware::map_response(
                |mut response: Response| async move {
                    response
                        .headers_mut()
                        .insert("x-layered", HeaderValue::from_static("yes"));
                    response
                },
            ))
            .into();

        let reply = testing::get(&app, "/openapi.json").await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers["x-layered"], "yes");
    }

    #[tokio::test]
    async fn schemas_are_json_schema_2020_12() {
        let document = document().await;

        // A tuple is `prefixItems`, as OpenAPI 3.1's dialect has it.
        let pair = &document["components"]["schemas"]["Pair"]["properties"]["pair"];
        assert_eq!(pair["prefixItems"].as_array().unwrap().len(), 2, "{pair}");
        assert!(!pair["items"].is_array(), "{pair}");
    }

    #[tokio::test]
    async fn streams_document_their_error_line() {
        let document = document().await;
        let line = &document["paths"]["/count"]["post"]["responses"]["200"]["content"]["application/x-ndjson"]
            ["schema"]["anyOf"];
        assert_eq!(line[0]["type"], "integer");
        assert_eq!(
            line[1]["properties"]["error"]["$ref"],
            "#/components/schemas/Error"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_endpoint_at_the_documents_path_stays_within_the_limits() {
        async fn slow() -> Plain {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            Plain::from("done")
        }
        let app: axum::Router = Router::new()
            .route("/", slow)
            .limits(crate::endpoint::Limits::new().max_concurrency(1))
            .openapi(OpenApi::new("slow", "1.0.0").path("/"))
            .into();

        let requests = (0..2)
            .map(|_| testing::request(axum::http::Method::POST, "/", None))
            .collect();
        let mut statuses: Vec<_> = testing::send_all(&app, requests)
            .await
            .into_iter()
            .map(|reply| reply.status)
            .collect();
        statuses.sort_unstable();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE]);
        assert_eq!(testing::get(&app, "/").await.status, StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn an_applications_head_handler_at_the_documents_path_is_limited() {
        async fn slow() {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
        let head: axum::Router =
            axum::Router::new().route("/openapi.json", axum::routing::head(slow));
        let app: axum::Router = Router::new()
            .merge(head)
            .limits(crate::endpoint::Limits::new().timeout(std::time::Duration::from_secs(1)))
            .openapi(OpenApi::new("head", "1.0.0"))
            .into();

        let head = testing::request(axum::http::Method::HEAD, "/openapi.json", None);
        assert_eq!(
            testing::send(&app, head).await.status,
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            testing::get(&app, "/openapi.json").await.status,
            StatusCode::OK
        );
    }

    #[test]
    fn errors_merge_with_a_response_for_the_status() {
        let operation = aide::generate::in_context(|ctx| {
            let mut operation = aide::openapi::Operation::default();
            let busy = super::json_response::<Embedding>(ctx, "Busy, in other words.");
            super::set_response(
                &mut operation,
                Some(aide::openapi::StatusCode::Code(503)),
                busy,
            );
            super::limit_errors(ctx, &mut operation);
            operation
        });
        let responses = operation.responses.unwrap();
        let aide::openapi::ReferenceOr::Item(busy) =
            &responses.responses[&aide::openapi::StatusCode::Code(503)]
        else {
            panic!("an inline response");
        };
        let schema = busy.content["application/json"].schema.as_ref().unwrap();
        let either = schema.json_schema.get("anyOf").unwrap().as_array().unwrap();
        assert_eq!(either.len(), 2, "the body and the overload error");
        assert!(busy.description.contains("Or: The service is unavailable"));
    }

    #[tokio::test]
    async fn the_docs_page_is_served_with_a_ui_feature() {
        let app: axum::Router = Router::new()
            .route("/embed", embed)
            .openapi(OpenApi::new("embedder", "1.0.0"))
            .into();
        let reply = testing::get(&app, "/docs").await;

        if super::UI {
            assert_eq!(reply.status, StatusCode::OK);
            let page = reply.body.as_str().unwrap();
            assert!(page.contains("openapi.json"), "links to the document");
        } else {
            assert_eq!(reply.status, StatusCode::NOT_FOUND);
        }
    }

    #[test]
    fn the_docs_page_links_to_the_document_relatively() {
        assert_eq!(relative("/docs", "/openapi.json"), "openapi.json");
        assert_eq!(relative("/v1/docs", "/v1/openapi.json"), "openapi.json");
        assert_eq!(relative("/v1/docs", "/openapi.json"), "../openapi.json");
        assert_eq!(relative("/docs/", "/openapi.json"), "../openapi.json");
        assert_eq!(relative("/docs", "/"), "./");
        assert_eq!(relative("/spec/ui", "/spec"), "../spec");
        assert_eq!(relative("/spec/ui", "/spec/v1.json"), "v1.json");
        assert_eq!(relative("/docs", "/api:v1"), "./api:v1");
        assert_eq!(relative("/docs", "/v1/api:x"), "v1/api:x");
        // The URL itself, as the route is registered: escaped for the page
        // only, where its value is the same.
        assert_eq!(
            relative("/docs", "/team's/<openapi>.json"),
            "team's/<openapi>.json"
        );
        assert_eq!(
            in_script("team's/<openapi>.json"),
            r"team\u0027s/\u003Copenapi\u003E.json"
        );
    }

    #[test]
    #[should_panic(expected = "the router already has an OpenAPI document")]
    fn a_router_has_one_document() {
        let _ = Router::<()>::new()
            .openapi(OpenApi::new("first", "1.0.0"))
            .openapi(OpenApi::new("second", "1.0.0").path("/second.json"));
    }

    #[test]
    #[should_panic(
        expected = "set tasks, limits, config, openapi, models and health on the outermost router"
    )]
    fn the_document_belongs_to_the_outermost_router() {
        let inner = Router::<()>::new().openapi(OpenApi::new("inner", "1.0.0"));
        let _ = Router::<()>::new().merge(inner);
    }

    #[test]
    fn operation_ids_name_the_method_and_path() {
        assert_eq!(
            operation_id("post", "/users/{user_id}/summarize"),
            "post_users_user_id_summarize"
        );
        assert_eq!(operation_id("get", "/"), "get");
        assert_eq!(
            operation_id("post", "/text-to-speech"),
            "post_text_to_speech"
        );
    }
}
