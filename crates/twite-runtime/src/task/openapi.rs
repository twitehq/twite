//! The operations of a task endpoint and its task routes, in the OpenAPI
//! document.

use aide::generate::GenContext;
use aide::openapi::{Operation, Parameter, ReferenceOr, Response, StatusCode};
use schemars::JsonSchema;

use super::{StatusQuery, TaskInfo, route_paths};
use crate::extract::{Path, Query};
use crate::openapi::{self, Documented, OperationInput as _};

/// The task id in the task routes' paths.
#[derive(JsonSchema)]
#[expect(dead_code, reason = "only its schema is used")]
struct TaskId {
    /// The task's id, from the `Location` its endpoint answered with.
    task_id: String,
}

/// The operations of the task endpoint at `path`, whose own handler's is
/// `inner`: its own, which accepts tasks, and its task routes'.
pub(super) fn operations(path: &str, inner: &Documented) -> (Documented, Vec<Documented>) {
    let [task, result, cancel, retry] = route_paths(path);

    let submit = inner.clone().map(|ctx, operation| {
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
        openapi::set_response(
            operation,
            Some(StatusCode::Code(202)),
            openapi::json_response::<TaskInfo>(
                ctx,
                "The task was accepted: follow it at the `Location` header.",
            ),
        );
        add_or_describe(ctx, operation, 400, "The `Idempotency-Key` is invalid.");
        add_or_describe(
            ctx,
            operation,
            422,
            "The `Idempotency-Key` was used for another request.",
        );
    });

    let status = route(inner, "get", &task, |ctx, operation| {
        operation.summary = Some("A task's status".to_owned());
        Query::<StatusQuery>::operation_input(ctx, operation);
        for (status, response) in Query::<StatusQuery>::inferred_early_responses(ctx, operation) {
            openapi::set_response(operation, status, response);
        }
        set_info(
            ctx,
            operation,
            200,
            "The task, with `Retry-After` until it finishes.",
        );
    });
    let delete = route(inner, "delete", &task, |ctx, operation| {
        operation.summary = Some("Removes a task".to_owned());
        openapi::set_response(
            operation,
            Some(StatusCode::Code(204)),
            Response {
                description: "The task was removed.".to_owned(),
                ..Response::default()
            },
        );
        openapi::add_errors(ctx, operation, &[(409, "The task has not finished.")]);
    });
    let result = {
        let inner = inner.clone();
        route(&inner.clone(), "get", &result, move |ctx, operation| {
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
        })
    };
    let cancel = route(inner, "post", &cancel, |ctx, operation| {
        operation.summary = Some("Cancels a task".to_owned());
        set_info(ctx, operation, 200, "The cancelled task.");
        openapi::add_errors(ctx, operation, &[(409, "The task has already finished.")]);
    });
    let retry = route(inner, "post", &retry, |ctx, operation| {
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

/// A task route's operation: the endpoint's path parameters and the task id,
/// then what `build` adds, and the error for an unknown task.
fn route(
    inner: &Documented,
    method: &'static str,
    path: &str,
    build: impl Fn(&mut GenContext, &mut Operation) + Send + Sync + 'static,
) -> Documented {
    let inner = inner.clone();
    Documented::new(method, path, move |ctx| {
        let parameters = inner
            .generate(ctx)
            .parameters
            .into_iter()
            .filter(|parameter| matches!(parameter, ReferenceOr::Item(Parameter::Path { .. })))
            .collect();
        let mut operation = Operation {
            parameters,
            ..Operation::default()
        };
        Path::<TaskId>::operation_input(ctx, &mut operation);
        build(ctx, &mut operation);
        openapi::add_errors(
            ctx,
            &mut operation,
            &[(404, "There is no such task, or it expired.")],
        );
        operation
    })
}

/// Adds an error response with `status`, or, if the operation has one,
/// adds `description` to it.
fn add_or_describe(
    ctx: &mut GenContext,
    operation: &mut Operation,
    status: u16,
    description: &str,
) {
    let existing = operation
        .responses
        .as_mut()
        .and_then(|responses| responses.responses.get_mut(&StatusCode::Code(status)));
    match existing {
        Some(ReferenceOr::Item(response)) => {
            response.description = format!("{} Or: {description}", response.description);
        }
        _ => openapi::add_errors(ctx, operation, &[(status, description)]),
    }
}

/// Sets a response of a task's [`TaskInfo`].
fn set_info(ctx: &mut GenContext, operation: &mut Operation, status: u16, description: &str) {
    let response = openapi::json_response::<TaskInfo>(ctx, description);
    openapi::set_response(operation, Some(StatusCode::Code(status)), response);
}
