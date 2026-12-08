//! The table, as `migrations/sqlite` makes it.

diesel::table! {
    /// Tasks, one row each.
    twite_tasks (id) {
        /// The task's id.
        id -> Text,
        /// The route, as declared.
        route -> Text,
        /// The path it was submitted to.
        path -> Text,
        /// Its status, as `TaskStatus::as_str` names it.
        status -> Text,
        /// When it was submitted, in microseconds since the Unix epoch.
        created_at -> BigInt,
        /// When its handler started.
        started_at -> Nullable<BigInt>,
        /// When it finished.
        finished_at -> Nullable<BigInt>,
        /// The task it retries.
        retry_of -> Nullable<Text>,
        /// Its `Idempotency-Key`.
        idempotency_key -> Nullable<Text>,
        /// The SHA-256 of its request.
        fingerprint -> Nullable<Binary>,
        /// Its request's method.
        request_method -> Nullable<Text>,
        /// Its request's URI.
        request_uri -> Nullable<Text>,
        /// Its request's headers, as JSON.
        request_headers -> Nullable<Binary>,
        /// Its request's body.
        request_body -> Nullable<Binary>,
        /// Its response's status code.
        result_status -> Nullable<Integer>,
        /// Its response's headers, as JSON.
        result_headers -> Nullable<Binary>,
        /// Its response's body.
        result_body -> Nullable<Binary>,
    }
}
