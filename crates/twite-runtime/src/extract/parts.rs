//! Extractors of the request's head: [`Path`], [`Query`], [`State`] and
//! [`Local`].

use std::any::type_name;

use aide::generate::GenContext;
use aide::openapi::{
    Operation, Parameter, ParameterData, ParameterSchemaOrContent, PathStyle, QueryStyle,
};
use aide::operation::add_parameters;
use axum::extract::FromRef;
use axum::http::request::Parts;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use twite_core::{Error, Result};

use super::FromRequestParts;
use crate::openapi;
use crate::sealed::{Sealed, Spec};

/// Path parameters, such as the `id` in `/users/{id}`.
///
/// Parameters that do not parse are an
/// [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error. A struct's
/// fields are the parameters of their names; a single value, a tuple, a list
/// or a map takes the path's parameters in order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Path<T>(pub T);

wrapper!(Path);

impl<T> Sealed for Path<T> {}

impl<T, S> FromRequestParts<S> for Path<T>
where
    T: DeserializeOwned + JsonSchema + Send,
    S: Send + Sync,
{
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        let axum::extract::Path(value) =
            <axum::extract::Path<T> as axum::extract::FromRequestParts<S>>::from_request_parts(
                parts, state,
            )
            .await?;
        Ok(Self(value))
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            document_path::<T>(ctx, operation);
            openapi::add_errors(ctx, operation, &[(400, "A path parameter does not parse.")]);
        });
    }
}

/// Documents the path parameters a `Path<T>` reads.
fn document_path<T: JsonSchema>(ctx: &mut GenContext, operation: &mut Operation) {
    let schema = ctx.schema.subschema_for::<T>();
    let resolved = ctx.resolve_schema(&schema).clone();
    // An object's fields, a flattened enum's too, are the parameters of
    // their names, and its other properties, if open, the other captures.
    // A map has no fields: all its values, so every capture, have one schema.
    let other = resolved
        .get("additionalProperties")
        .filter(|other| other.is_object());
    let parameters = is_object(ctx, schema.as_value())
        .then(|| named_parameters(ctx, &schema, Location::Path))
        .filter(|parameters| other.is_none() || !parameters.is_empty());
    if let Some(parameters) = parameters {
        if let Some(other) = other {
            // For the captures its fields do not name, as another
            // `Path<T>`'s may, and which the path knows once it is whole.
            let names: Vec<&str> = parameters
                .iter()
                .map(|parameter| parameter.parameter_data_ref().name.as_str())
                .collect();
            let mut others = match operation.extensions.shift_remove(openapi::PATH_OTHER) {
                Some(serde_json::Value::Array(others)) => others,
                _ => Vec::new(),
            };
            others.push(serde_json::json!({"names": names, "schema": other}));
            operation.extensions.insert(
                openapi::PATH_OTHER.to_owned(),
                serde_json::Value::Array(others),
            );
        }
        add_parameters(ctx, operation, parameters);
        return;
    }
    // Other values have no names: the path names them when the document is
    // made. A tuple's are in order, and a list's or map's values all have one
    // schema: a pair's second value, for a list of pairs of name and value.
    let schemas = if let Some(serde_json::Value::Array(items)) = resolved.get("prefixItems") {
        serde_json::Value::Array(items.clone())
    } else if let Some(each) = resolved
        .get("items")
        .or_else(|| resolved.get("additionalProperties"))
        .filter(|each| each.is_object())
    {
        let each = match each.get("prefixItems") {
            Some(serde_json::Value::Array(pair)) if pair.len() == 2 => pair[1].clone(),
            _ => each.clone(),
        };
        serde_json::json!({"each": each})
    } else {
        serde_json::json!([schema.to_value()])
    };
    // Another `Path<T>` of the same values: they must pass both.
    let schemas = match operation.extensions.shift_remove(openapi::PATH_SCHEMAS) {
        Some(earlier) => merge_path_schemas(&earlier, &schemas),
        None => schemas,
    };
    operation
        .extensions
        .insert(openapi::PATH_SCHEMAS.to_owned(), schemas);
}

/// Whether `schema` is an object's, or one of the schemas it composes is,
/// at any depth, such as a flattened enum's variant: not a value of its own,
/// as an enum of unit variants is, whose `oneOf` is of strings.
fn is_object(ctx: &GenContext, schema: &serde_json::Value) -> bool {
    collect(ctx, schema, &mut Vec::new()).object
}

/// The fields of `schema`, an object's: its properties, and those of the
/// schemas it composes, such as a flattened enum's variants'. One that only
/// some of its variants have is not required.
fn fields(ctx: &GenContext, schema: &serde_json::Value) -> Vec<(String, Field)> {
    collect(ctx, schema, &mut Vec::new()).fields
}

/// The schema `schema` refers to, or `schema`.
fn resolve(ctx: &GenContext, schema: &serde_json::Value) -> serde_json::Value {
    match schemars::Schema::try_from(schema.clone()) {
        Ok(schema) => ctx.resolve_schema(&schema).as_value().clone(),
        Err(_) => schema.clone(),
    }
}

/// A field a value can have: its schema, and whether every value has it.
struct Field {
    schema: serde_json::Value,
    required: bool,
}

/// What a schema says of the objects it allows.
#[derive(Default)]
struct Collected {
    fields: Vec<(String, Field)>,
    /// The names every value must have, which a field from another schema
    /// it is composed with may be: `allOf: [{properties}, {required}]`.
    required: Vec<String>,
    /// Whether it is an object's, or a schema it composes is.
    object: bool,
}

/// Collects what `schema` says of its objects, and the schemas it composes,
/// at any depth: with a `$ref`, what it says itself and what the schema it
/// refers to says, as both apply. A reference to a schema it is within,
/// `within`, adds nothing more: its fields are already there.
fn collect(ctx: &GenContext, schema: &serde_json::Value, within: &mut Vec<String>) -> Collected {
    let Some(reference) = schema.get("$ref").and_then(serde_json::Value::as_str) else {
        return collect_own(ctx, schema, within);
    };
    let mut own = schema.clone();
    if let Some(own) = own.as_object_mut() {
        own.remove("$ref");
    }
    let mut collected = collect_own(ctx, &own, within);
    if !within.iter().any(|seen| seen == reference) {
        within.push(reference.to_owned());
        let referred = resolve(ctx, schema);
        compose(&mut collected, collect(ctx, &referred, within));
        within.pop();
        settle(&mut collected);
    }
    collected
}

/// Collects what `schema`, without a `$ref`, says of its objects, and the
/// schemas it composes.
fn collect_own(
    ctx: &GenContext,
    schema: &serde_json::Value,
    within: &mut Vec<String>,
) -> Collected {
    let mut collected = Collected {
        fields: schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, schema)| {
                let field = Field {
                    schema: schema.clone(),
                    required: false,
                };
                (name.clone(), field)
            })
            .collect(),
        required: schema
            .get("required")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        object: schema.get("type").is_some_and(|kind| kind == "object")
            || schema.get("properties").is_some(),
    };
    let mut branches = |keyword: &str| -> Vec<Collected> {
        schema
            .get(keyword)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .map(|branch| collect(ctx, branch, within))
            .collect()
    };
    // Every one of `allOf` applies, as the properties do, its requirements
    // too.
    for branch in branches("allOf") {
        compose(&mut collected, branch);
    }
    // One or some of `oneOf` and `anyOf`: a field all of them require is.
    for keyword in ["oneOf", "anyOf"] {
        let variants = branches(keyword);
        collected.object |= variants.iter().any(|variant| variant.object);
        let required = variants
            .iter()
            .map(|variant| variant.required.clone())
            .reduce(|all, some| all.into_iter().filter(|name| some.contains(name)).collect())
            .unwrap_or_default();
        collected.required.extend(required);
        let fields = variants.into_iter().map(|variant| variant.fields).collect();
        for (name, field) in either(fields) {
            add_field(&mut collected.fields, name, field);
        }
    }
    settle(&mut collected);
    collected
}

/// Adds what `other`, a schema that applies with `collected`'s, says.
fn compose(collected: &mut Collected, other: Collected) {
    collected.object |= other.object;
    collected.required.extend(other.required);
    for (name, field) in other.fields {
        add_field(&mut collected.fields, name, field);
    }
}

/// Requires the fields the requirements name, of whichever schema.
fn settle(collected: &mut Collected) {
    for (name, field) in &mut collected.fields {
        field.required |= collected.required.contains(name);
    }
}

/// The fields of one of `variants`: each one's, required if every variant
/// requires it, of the schemas the variants give it.
fn either(variants: Vec<Vec<(String, Field)>>) -> Vec<(String, Field)> {
    let count = variants.len();
    let mut either: Vec<(String, Vec<serde_json::Value>, usize)> = Vec::new();
    for variant in variants {
        for (name, field) in variant {
            let index = either
                .iter()
                .position(|(seen, ..)| *seen == name)
                .unwrap_or_else(|| {
                    either.push((name, Vec::new(), 0));
                    either.len() - 1
                });
            let (_, schemas, required) = &mut either[index];
            if !schemas.contains(&field.schema) {
                schemas.push(field.schema);
            }
            *required += usize::from(field.required);
        }
    }
    either
        .into_iter()
        .map(|(name, mut schemas, required)| {
            let schema = if schemas.len() == 1 {
                schemas.remove(0)
            } else {
                serde_json::json!({"anyOf": schemas})
            };
            let field = Field {
                schema,
                required: required == count,
            };
            (name, field)
        })
        .collect()
}

/// Adds `field` to `fields`, which may have it already: then it must pass
/// both schemas, and is required if either requires it.
fn add_field(fields: &mut Vec<(String, Field)>, name: String, field: Field) {
    match fields.iter_mut().find(|(seen, _)| *seen == name) {
        Some((_, seen)) => {
            seen.schema = openapi::both(&seen.schema, &field.schema);
            seen.required |= field.required;
        }
        None => fields.push((name, field)),
    }
}

/// Where named parameters are.
#[derive(Clone, Copy)]
enum Location {
    Path,
    Query,
}

/// The parameters of `schema`'s fields, an object's: every one it can have.
fn named_parameters(
    ctx: &GenContext,
    schema: &schemars::Schema,
    location: Location,
) -> Vec<Parameter> {
    fields(ctx, schema.as_value())
        .into_iter()
        .filter_map(|(name, field)| {
            let schema = schemars::Schema::try_from(field.schema).ok()?;
            let parameter_data = ParameterData {
                name,
                description: schema
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                required: field.required,
                deprecated: None,
                format: ParameterSchemaOrContent::Schema(aide::openapi::SchemaObject {
                    json_schema: schema,
                    example: None,
                    external_docs: None,
                }),
                example: None,
                examples: std::iter::empty().collect(),
                explode: None,
                extensions: std::iter::empty().collect(),
            };
            Some(match location {
                Location::Path => Parameter::Path {
                    parameter_data,
                    style: PathStyle::Simple,
                },
                Location::Query => Parameter::Query {
                    parameter_data,
                    allow_reserved: false,
                    style: QueryStyle::Form,
                    allow_empty_value: None,
                },
            })
        })
        .collect()
}

/// The path schemas of two `Path<T>`: in order, or `{"each": schema}`.
fn merge_path_schemas(earlier: &serde_json::Value, later: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;

    let each = |value: &Value| value.get("each").cloned();
    match (earlier, later) {
        (Value::Array(earlier), Value::Array(later)) => {
            let length = earlier.len().max(later.len());
            let merged = (0..length).map(|index| match (earlier.get(index), later.get(index)) {
                (Some(earlier), Some(later)) => openapi::both(earlier, later),
                (Some(only), None) | (None, Some(only)) => only.clone(),
                (None, None) => unreachable!("within both lengths"),
            });
            Value::Array(merged.collect())
        }
        // Positions against one schema for every value: each position must
        // pass it too.
        (Value::Array(positions), other) | (other, Value::Array(positions)) => match each(other) {
            Some(each) => Value::Array(
                positions
                    .iter()
                    .map(|position| openapi::both(position, &each))
                    .collect(),
            ),
            None => Value::Array(positions.clone()),
        },
        (earlier, later) => match (each(earlier), each(later)) {
            (Some(earlier), Some(later)) => {
                serde_json::json!({"each": openapi::both(&earlier, &later)})
            }
            _ => later.clone(),
        },
    }
}

/// The query string, such as `?page=2`.
///
/// A query that does not parse is an
/// [`InvalidInput`](twite_core::ErrorKind::InvalidInput) error. `T`'s fields
/// are the query's parameters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Query<T>(pub T);

wrapper!(Query);

impl<T> Sealed for Query<T> {}

impl<T, S> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned + JsonSchema + Send,
    S: Send + Sync,
{
    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        let axum::extract::Query(value) =
            <axum::extract::Query<T> as axum::extract::FromRequestParts<S>>::from_request_parts(
                parts, state,
            )
            .await?;
        Ok(Self(value))
    }

    fn describe(spec: &mut Spec<'_>) {
        spec.document(|ctx, operation| {
            // Its fields, a flattened enum's too.
            let schema = ctx.schema.subschema_for::<T>();
            let parameters = named_parameters(ctx, &schema, Location::Query);
            add_parameters(ctx, operation, parameters);
            openapi::add_errors(ctx, operation, &[(400, "The query does not parse.")]);
        });
    }
}

/// A value of the application's state, such as a configuration.
///
/// Or a client of another service.
///
/// The state is the router's, set with
/// [`with_state`](crate::Router::with_state); a value of it is reached through
/// axum's `FromRef`, which `#[derive(FromRef)]` implements for each field of a
/// state struct.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct State<T>(pub T);

wrapper!(State);

impl<T> Sealed for State<T> {}

impl<T, S> FromRequestParts<S> for State<T>
where
    T: FromRef<S> + Send,
    S: Send + Sync,
{
    fn from_request_parts(_: &mut Parts, state: &S) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(Ok(Self(T::from_ref(state))))
    }
}

/// A value a tower layer put in the request's extensions.
///
/// Such as the caller an authentication layer resolved.
///
/// It is how middleware hands values to endpoints:
///
/// ```
/// use axum::extract::Request;
/// use axum::middleware::{Next, from_fn};
/// use axum::response::Response;
/// use twite_runtime::Router;
/// use twite_runtime::extract::{Local, Text};
///
/// #[derive(Clone)]
/// struct User(String);
///
/// async fn authenticate(mut request: Request, next: Next) -> Response {
///     request.extensions_mut().insert(User("ada".to_owned()));
///     next.run(request).await
/// }
///
/// async fn whoami(Local(user): Local<User>) -> Text {
///     Text(user.0)
/// }
///
/// let app: Router = Router::new()
///     .route("/whoami", whoami)
///     .layer(from_fn(authenticate));
/// ```
///
/// A request without one, because no layer set it, is an
/// [`Internal`](twite_core::ErrorKind::Internal) error: a mistake in the
/// application, not in the request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Local<T>(pub T);

wrapper!(Local);

impl<T> Sealed for Local<T> {}

impl<T, S> FromRequestParts<S> for Local<T>
where
    T: Clone + Send + Sync + 'static,
    S: Send + Sync,
{
    fn from_request_parts(parts: &mut Parts, _: &S) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(
            parts
                .extensions
                .get::<T>()
                .cloned()
                .map(Self)
                .ok_or_else(|| {
                    Error::internal(format!(
                        "no layer set a `{}` in the request's extensions",
                        type_name::<T>()
                    ))
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::{FromRef, Request};
    use axum::http::{Method, StatusCode};
    use axum::middleware::{Next, from_fn};
    use axum::response::Response;
    use serde::Deserialize;
    use serde_json::json;

    use super::{Local, Path, Query, State};
    use crate::extract::{Json, Text};
    use crate::{Router, testing};

    #[derive(Debug, Deserialize, schemars::JsonSchema)]
    struct Page {
        page: u32,
    }

    async fn user(Path(id): Path<u32>) -> Json<u32> {
        Json(id)
    }

    async fn list(Query(page): Query<Page>) -> Json<u32> {
        Json(page.page)
    }

    /// A `POST` request with no body.
    fn post(path: &str) -> Request {
        testing::request(Method::POST, path, None)
    }

    #[tokio::test]
    async fn path_and_query_are_read_and_their_rejections_are_twite_errors() {
        let app: axum::Router = Router::new()
            .route("/users/{id}", user)
            .route("/list", list)
            .into();

        let reply = testing::send(&app, post("/users/7")).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!(7)));
        let reply = testing::send(&app, post("/list?page=3")).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!(3)));

        let reply = testing::send(&app, post("/users/seven")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");
        let reply = testing::send(&app, post("/list?page=x")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.body["kind"], "invalid_input");
    }

    #[tokio::test]
    async fn locals_come_from_layers() {
        #[derive(Clone)]
        struct User(String);

        async fn authenticate(mut request: Request, next: Next) -> Response {
            request.extensions_mut().insert(User("ada".to_owned()));
            next.run(request).await
        }
        async fn whoami(Local(user): Local<User>) -> Text {
            Text(user.0)
        }

        let app: axum::Router = Router::new()
            .route("/whoami", whoami)
            .layer(from_fn(authenticate))
            .into();
        let reply = testing::send(&app, post("/whoami")).await;
        assert_eq!((reply.status, reply.body), (StatusCode::OK, json!("ada")));

        let app: axum::Router = Router::new().route("/whoami", whoami).into();
        let reply = testing::send(&app, post("/whoami")).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body["kind"], "internal");
    }

    #[tokio::test]
    async fn state_is_reached_through_from_ref() {
        #[derive(Clone)]
        struct Greeting(&'static str);

        #[derive(Clone, FromRef)]
        struct App {
            greeting: Greeting,
            count: u32,
        }

        async fn greet(State(greeting): State<Greeting>, State(count): State<u32>) -> Text {
            Text(format!("{} {count}", greeting.0))
        }

        let app: axum::Router = Router::new()
            .route("/greet", greet)
            .with_state(App {
                greeting: Greeting("hello"),
                count: 2,
            })
            .into();
        let reply = testing::send(&app, post("/greet")).await;
        assert_eq!(
            (reply.status, reply.body),
            (StatusCode::OK, json!("hello 2"))
        );
    }
}
