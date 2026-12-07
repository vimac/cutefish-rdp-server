//! CLIPRDR backend and factory: bridges IronRDP's clipboard channel to the
//! local clipboard worker through owned domain values.

mod backend;
mod factory;

pub use factory::ClipboardFactory;
