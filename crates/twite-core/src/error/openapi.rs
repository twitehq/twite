//! [`Error`] in OpenAPI documents: its schema, as the response of a failure.

use aide::OperationOutput;
use aide::generate::GenContext;
use aide::openapi::{MediaType, Operation, Response, SchemaObject, StatusCode};

use super::Error;

/// An error is a JSON response of [`Error`]'s schema, the default response of
/// an operation returning `Result<T, Error>`.
impl OperationOutput for Error {
    type Inner = Self;

    fn operation_response(ctx: &mut GenContext, _: &mut Operation) -> Option<Response> {
        let json_schema = ctx.schema.subschema_for::<Self>();
        let mut response = Response {
            description: "An error, as `kind`, `code` and `message`.".to_owned(),
            ..Response::default()
        };
        response.content.insert(
            "application/json".to_owned(),
            MediaType {
                schema: Some(SchemaObject {
                    json_schema,
                    example: None,
                    external_docs: None,
                }),
                ..MediaType::default()
            },
        );
        Some(response)
    }

    fn inferred_responses(
        ctx: &mut GenContext,
        operation: &mut Operation,
    ) -> Vec<(Option<StatusCode>, Response)> {
        Self::operation_response(ctx, operation)
            .map(|response| (None, response))
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use aide::OperationOutput as _;
    use aide::generate::in_context;
    use aide::openapi::Operation;
    use serde_json::json;

    use super::Error;

    #[test]
    fn errors_are_the_default_response_with_their_schema() {
        let (responses, schema) = in_context(|ctx| {
            let responses = Error::inferred_responses(ctx, &mut Operation::default());
            let schema = serde_json::to_value(ctx.schema.subschema_for::<Error>()).unwrap();
            (responses, schema)
        });

        assert_eq!(responses.len(), 1);
        let (status, response) = &responses[0];
        assert!(status.is_none(), "the default response");
        assert!(response.content.contains_key("application/json"));
        assert_eq!(schema, json!({"$ref": "#/components/schemas/Error"}));
    }
}
