//! Expression & value evaluation (scalars, three-valued logic conditions,
//! date/time arithmetic, printf formatting, JSON, LIKE/GLOB, parameters, names).

pub(crate) mod condition;
pub(crate) mod dates;
pub(crate) mod format;
pub(crate) mod json;
pub(crate) mod known;
pub(crate) mod like;
pub(crate) mod list;
pub(crate) mod names;
pub(crate) mod params;
pub(crate) mod scalar;
