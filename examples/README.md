# Examples

Small services, one feature each. Run one with `cargo run -p example-<name>`;
each `main.rs` says how to call it.

| Example | Shows |
|---|---|
| [`hello`](hello) | One endpoint, health probes and the usual layers |
| [`models`](models) | A model loaded in the background, with readiness waiting for it |
| [`batching`](batching) | A batch endpoint: concurrent requests run in one batch |
| [`tasks`](tasks) | A task endpoint, followed and waited for under its path |
| [`streaming`](streaming) | Server-Sent Events and newline-delimited JSON responses |
| [`uploads`](uploads) | A multipart form read into a struct, with a file streamed to disk |
| [`openapi`](openapi) | An OpenAPI document made from the endpoints' types, and a page to browse it |
| [`config`](config) | Configuration from a file and the environment, with a section of the application's own |
