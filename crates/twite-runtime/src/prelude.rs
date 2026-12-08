//! The items most services use, for a glob import:
//!
//! ```
//! use twite_runtime::prelude::*;
//! ```

pub use twite_core::{Error, Result};

pub use crate::endpoint::{EndpointExt, GIB, KIB, MIB};
pub use crate::extract::Json;
pub use crate::{Router, serve};
