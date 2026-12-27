//! [`BatchOutput`]: what a batch function or service may return.

use twite_core::{Error, Result};

use super::items::Batch;

/// What a batch returns: one output per input, or one error for all.
///
/// The outputs are in the inputs' order.
///
/// | Returned | Meaning |
/// |---|---|
/// | `Batch<Out>` or `Vec<Out>` | One output per input. |
/// | `Result<Batch<Out>, E>` or `Result<Vec<Out>, E>` | On error, every request in the batch gets it. |
///
/// For inputs that fail on their own, make each output a result: as a
/// response, `Result<Json<T>, Error>` answers each request with its own
/// error.
///
/// `E` is anything that converts into an [`Error`]. If the number of outputs
/// does not match the number of inputs, every request gets an
/// [`Internal`](twite_core::ErrorKind::Internal) error.
pub trait BatchOutput {
    /// The output for one input.
    type Item;

    /// Converts into one result per input, given the number of inputs.
    fn into_results(self, len: usize) -> Vec<Result<Self::Item>>;
}

impl<T> BatchOutput for Vec<T> {
    type Item = T;

    fn into_results(self, len: usize) -> Vec<Result<T>> {
        if self.len() != len {
            return mismatch(len, self.len());
        }
        self.into_iter().map(Ok).collect()
    }
}

impl<T> BatchOutput for Batch<T> {
    type Item = T;

    fn into_results(self, len: usize) -> Vec<Result<T>> {
        self.into_inner().into_results(len)
    }
}

impl<B, E> BatchOutput for Result<B, E>
where
    B: BatchOutput,
    E: Into<Error>,
{
    type Item = B::Item;

    fn into_results(self, len: usize) -> Vec<Result<B::Item>> {
        match self {
            Ok(outputs) => outputs.into_results(len),
            Err(error) => replicate(error.into(), len),
        }
    }
}

/// One result per input, made of the outputs of several batches.
pub(super) struct Grouped<T>(pub(super) Vec<Result<T>>);

impl<T> BatchOutput for Grouped<T> {
    type Item = T;

    fn into_results(self, len: usize) -> Vec<Result<T>> {
        if self.0.len() != len {
            return mismatch(len, self.0.len());
        }
        self.0
    }
}

/// The same error for every request of a batch. The first keeps the source;
/// the others are copies without it, so the cause is logged once.
pub(super) fn replicate<T>(error: Error, len: usize) -> Vec<Result<T>> {
    let template = copy(&error);
    std::iter::once(Err(error))
        .chain(std::iter::repeat_with(|| Err(copy(&template))))
        .take(len)
        .collect()
}

/// An [`Internal`](twite_core::ErrorKind::Internal) error for every request of
/// a batch.
pub(super) fn internal<T>(len: usize, cause: String) -> Vec<Result<T>> {
    replicate(Error::internal(cause), len)
}

fn mismatch<T>(len: usize, got: usize) -> Vec<Result<T>> {
    internal(
        len,
        format!("the batch returned {got} outputs for {len} inputs"),
    )
}

/// A copy of an error without its source, which cannot be cloned.
fn copy(error: &Error) -> Error {
    let copy =
        Error::new(error.kind(), error.message().to_owned()).with_code(error.code().to_owned());
    match error.retry_after() {
        Some(retry_after) => copy.with_retry_after(retry_after),
        None => copy,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use twite_core::{Error, ErrorKind};

    use super::BatchOutput;
    use crate::batch::Batch;

    #[test]
    fn outputs_become_one_result_per_input() {
        let results = Batch(vec![1, 2]).into_results(2);
        assert_eq!(
            results.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn a_whole_batch_error_reaches_every_request() {
        let failed: Result<Batch<u8>, Error> =
            Err(Error::unavailable("model unloaded").with_source(std::io::Error::other("gpu")));
        let results = failed.into_results(3);

        assert_eq!(results.len(), 3);
        for (index, result) in results.iter().enumerate() {
            let error = result.as_ref().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unavailable);
            assert_eq!(error.message(), "model unloaded");
            assert_eq!(error.source().is_some(), index == 0);
        }
    }

    #[test]
    fn a_wrong_number_of_outputs_is_internal() {
        let results = vec![1].into_results(2);

        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|r| r.as_ref().unwrap_err().kind() == ErrorKind::Internal)
        );
    }
}
