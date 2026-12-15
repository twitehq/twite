//! [`Batch`]: the inputs or outputs of one batch.

use std::ops::{Deref, DerefMut};

/// The inputs or outputs of one batch, one per request, in arrival order.
///
/// A batch function takes the inputs as a `Batch<In>`, where `In` is an
/// extractor such as `Json<T>` applied to each request, and returns a
/// `Batch<Out>`, where `Out` is each request's response:
///
/// ```
/// use twite_runtime::batch::Batch;
/// use twite_runtime::extract::Json;
///
/// async fn lengths(Batch(texts): Batch<Json<String>>) -> Batch<Json<usize>> {
///     texts
///         .into_iter()
///         .map(|Json(text)| Json(text.len()))
///         .collect()
/// }
/// ```
///
/// It is a `Vec`: it dereferences to one, and converts from and into one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Batch<T>(pub Vec<T>);

impl<T> Batch<T> {
    /// The items, as a `Vec`.
    #[must_use]
    pub fn into_inner(self) -> Vec<T> {
        self.0
    }
}

impl<T> Deref for Batch<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T> DerefMut for Batch<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.0
    }
}

impl<T> From<Vec<T>> for Batch<T> {
    fn from(items: Vec<T>) -> Self {
        Self(items)
    }
}

impl<T> From<Batch<T>> for Vec<T> {
    fn from(batch: Batch<T>) -> Self {
        batch.0
    }
}

impl<T> FromIterator<T> for Batch<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        Self(items.into_iter().collect())
    }
}

impl<T> IntoIterator for Batch<T> {
    type IntoIter = std::vec::IntoIter<T>;
    type Item = T;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a Batch<T> {
    type IntoIter = std::slice::Iter<'a, T>;
    type Item = &'a T;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
