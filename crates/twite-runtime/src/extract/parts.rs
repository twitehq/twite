//! Extractors of the request's head: [`Path`], [`Query`], [`State`] and
//! [`Local`].

use std::any::type_name;

use aide::generate::GenContext;
use aide::openapi::Operation;
use aide::operation::{ParamLocation, add_parameters, parameters_from_schema};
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
    if resolved.get("properties").is_some() {
        let parameters = parameters_from_schema(ctx, schema, ParamLocation::Path);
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
    } else if resolved.get("type").is_some_and(|kind| kind == "object")
        || ["allOf", "anyOf", "oneOf"]
            .iter()
            .any(|keyword| resolved.get(*keyword).is_some())
    {
        // An object whose fields are not plain properties, such as a
        // flattened enum's: its values are documented as strings.
        return;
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
            let schema = ctx.schema.subschema_for::<T>();
            let parameters = parameters_from_schema(ctx, schema, ParamLocation::Query);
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
