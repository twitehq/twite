//! The operations of a task endpoint and its task routes, in the OpenAPI
//! document.

use aide::generate::GenContext;
use aide::openapi::{
    Operation, Parameter, ParameterData, ParameterSchemaOrContent, ReferenceOr, Response,
    SchemaObject, StatusCode,
};

use super::{StatusQuery, TaskInfo, route_paths, task_id};
use crate::extract::{FromRequestParts, Query};
use crate::openapi::{self, Documented};
use crate::sealed::Spec;

/// The operations of the task endpoint at `path`, whose own handler's is
/// `inner`: its own, which accepts tasks, and its task routes'.
pub(super) fn operations(path: &str, inner: &Documented) -> (Documented, Vec<Documented>) {
    let [task, result, cancel, retry] = route_paths(path);
    let task_id = &task_id(path);

    let submit = inner.clone().map(submitted);

    let status = route(inner, "get", &task, task_id, |ctx, operation| {
        operation.summary = Some("A task's status".to_owned());
        <Query<StatusQuery> as FromRequestParts<()>>::describe(&mut Spec::operation(
            ctx, operation,
        ));
        set_info(
            ctx,
            operation,
            200,
            "The task, with `Retry-After` until it finishes.",
        );
    });
    let delete = route(inner, "delete", &task, task_id, |_, operation| {
        operation.summary = Some("Removes a task".to_owned());
        openapi::set_response(
            operation,
            Some(StatusCode::Code(204)),
            Response {
                description: "The task was removed, and cancelled if it had not finished."
                    .to_owned(),
                ..Response::default()
            },
        );
    });
    let result = {
        let inner = inner.clone();
        route(
            &inner.clone(),
            "get",
            &result,
            task_id,
            move |ctx, operation| {
                operation.summary = Some("A task's result".to_owned());
                // The responses of the endpoint's own handler and its
                // extractors, which ran with the task.
                if let Some(responses) = inner.generate(ctx).responses {
                    let kept = operation.responses.get_or_insert_with(Default::default);
                    kept.default = responses.default;
                    kept.responses.extend(responses.responses);
                }
                openapi::add_errors(
                    ctx,
                    operation,
                    &[(409, "The task has not finished, or was cancelled.")],
                );
                task_errors(ctx, operation);
            },
        )
    };
    let cancel = route(inner, "post", &cancel, task_id, |ctx, operation| {
        operation.summary = Some("Cancels a task".to_owned());
        set_info(ctx, operation, 200, "The cancelled task.");
        openapi::add_errors(ctx, operation, &[(409, "The task has already finished.")]);
    });
    let retry = route(inner, "post", &retry, task_id, |ctx, operation| {
        operation.summary = Some("Retries a task".to_owned());
        set_info(
            ctx,
            operation,
            202,
            "The new task, which runs the request again: follow it at the `Location` header.",
        );
        openapi::add_errors(
            ctx,
            operation,
            &[(
                409,
                "The task has not finished, completed, or its request is no longer kept.",
            )],
        );
    });

    (submit, vec![status, delete, result, cancel, retry])
}

/// A task endpoint's own operation, from its handler's: it accepts the
/// task, and answers with its result only with `Prefer: wait=`.
fn submitted(ctx: &mut GenContext, operation: &mut Operation) {
    // The handler, and its extractors, run later: their responses are the
    // task's result, answered at once only with `Prefer: wait=` and a task
    // that finished in time.
    if let Some(responses) = &mut operation.responses {
        let condition = "With `Prefer: wait=`, the task's result if it finished in time:";
        for response in responses
            .responses
            .values_mut()
            .chain(responses.default.as_mut())
        {
            if let ReferenceOr::Item(response) = response {
                response.description = format!("{condition} {}", response.description);
            }
        }
    }
    // So are the errors the task can end with.
    openapi::add_errors(
        ctx,
        operation,
        &[
            (
                500,
                "With `Prefer: wait=`, a task whose handler panicked, or whose result was \
                 too large to keep.",
            ),
            (
                503,
                "With `Prefer: wait=`, a task the server stopped before it finished.",
            ),
            (504, "With `Prefer: wait=`, a task that ran out of time."),
            (
                409,
                "With `Prefer: wait=` and the `Idempotency-Key` of a canceled task, that it \
                 was canceled.",
            ),
        ],
    );
    // Merged with the handler's own `202`, a result with `Prefer: wait=`.
    let accepted = openapi::json_response::<TaskInfo>(
        ctx,
        "The task was accepted: follow it at the `Location` header.",
    );
    openapi::merge_response(operation, Some(StatusCode::Code(202)), accepted);
    operation.parameters.extend([
        header(
            "Prefer",
            "`wait=<seconds>` to wait that long for the task to finish, and answer its result \
             if it does.",
            "wait=10",
        ),
        header(
            "Idempotency-Key",
            "A key that makes a repeated request answer the task of the first, while it is \
             kept: 1 to 255 visible ASCII characters.",
            "4c1a8e30-requests-1",
        ),
    ]);
    openapi::add_errors(
        ctx,
        operation,
        &[
            (400, "The `Idempotency-Key` is invalid."),
            (422, "The `Idempotency-Key` was used for another request."),
        ],
    );
}

/// An optional header parameter, a string.
fn header(name: &str, description: &str, example: &str) -> ReferenceOr<Parameter> {
    ReferenceOr::Item(Parameter::Header {
        parameter_data: ParameterData {
            name: name.to_owned(),
            description: Some(description.to_owned()),
            required: false,
            deprecated: None,
            format: ParameterSchemaOrContent::Schema(SchemaObject {
                json_schema: schemars::json_schema!({"type": "string"}),
                example: None,
                external_docs: None,
            }),
            example: Some(example.into()),
            examples: std::iter::empty().collect(),
            explode: None,
            extensions: std::iter::empty().collect(),
        },
        style: aide::openapi::HeaderStyle::Simple,
    })
}

/// A task route's operation: the endpoint's path parameters and the task id,
/// then what `build` adds, and the error for an unknown task.
fn route(
    inner: &Documented,
    method: &'static str,
    path: &str,
    task_id: &str,
    build: impl Fn(&mut GenContext, &mut Operation) + Send + Sync + 'static,
) -> Documented {
    let inner = inner.clone();
    let task_id = task_id.to_owned();
    Documented::new(method, path, move |ctx| {
        let mut inner = inner.generate(ctx);
        let parameters = inner
            .parameters
            .into_iter()
            .filter(|parameter| matches!(parameter, ReferenceOr::Item(Parameter::Path { .. })))
            .collect();
        let mut operation = Operation {
            parameters,
            ..Operation::default()
        };
        // The endpoint's own path values, which its path names.
        for extension in [openapi::PATH_SCHEMAS, openapi::PATH_OTHER] {
            if let Some(schemas) = inner.extensions.shift_remove(extension) {
                operation.extensions.insert(extension.to_owned(), schemas);
            }
        }
        // Not the task's id, which the endpoint does not read, and which is
        // renamed once the path is whole, if a prefix captures its name.
        operation.extensions.insert(
            openapi::PATH_NOT_UNNAMED.to_owned(),
            serde_json::json!([task_id]),
        );
        operation
            .extensions
            .insert(openapi::PATH_TASK_ID.to_owned(), serde_json::json!(task_id));
        operation
            .parameters
            .push(ReferenceOr::Item(Parameter::Path {
                parameter_data: ParameterData {
                    name: task_id.clone(),
                    description: Some(
                        "The task's id, from the `Location` its endpoint answered with.".to_owned(),
                    ),
                    required: true,
                    deprecated: None,
                    format: ParameterSchemaOrContent::Schema(SchemaObject {
                        json_schema: schemars::json_schema!({"type": "string"}),
                        example: None,
                        external_docs: None,
                    }),
                    example: None,
                    examples: std::iter::empty().collect(),
                    explode: None,
                    extensions: std::iter::empty().collect(),
                },
                style: aide::openapi::PathStyle::Simple,
            }));
        build(ctx, &mut operation);
        openapi::add_errors(
            ctx,
            &mut operation,
            &[(404, "There is no such task, or it expired.")],
        );
        operation
    })
}

/// Adds the errors a task can end with besides its handler's: a panic or a
/// result too large to keep, the server stopping, and running out of time.
fn task_errors(ctx: &mut GenContext, operation: &mut Operation) {
    openapi::add_errors(
        ctx,
        operation,
        &[
            (
                500,
                "The task's handler panicked, or its result was too large to keep.",
            ),
            (503, "The server stopped before the task finished."),
            (504, "The task did not finish in time."),
        ],
    );
}

/// Sets a response of a task's [`TaskInfo`].
fn set_info(ctx: &mut GenContext, operation: &mut Operation, status: u16, description: &str) {
    let response = openapi::json_response::<TaskInfo>(ctx, description);
    openapi::set_response(operation, Some(StatusCode::Code(status)), response);
}
