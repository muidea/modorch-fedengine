//! Fail-closed SQL analysis, source binding and controlled index templates.
mod analysis;
mod binding;
mod ddl_intent;
mod index;
mod model;
mod mutation;
mod parameters;
mod pushdown;
mod temporal_pushdown;

pub use analysis::{Analyzer, BindingNamespace, RelationNames};
pub use ddl_intent::is_lossless_type_widening;
pub use index::{drop_index_name, index_ownership_target};
pub use model::{Analysis, DdlIntent, IndexIntent, IndexOwner, Kind, ObjectRef};
pub use mutation::{build_guarded_mutation_plan, validate_kingbase_text_literals};
pub use parameters::{cast_parameters, compact_parameters, infer_parameter_types, parameter_hints};
pub use pushdown::{
    rewrite as rewrite_pushdown,
    rewrite_with_temporal_and_case_context as rewrite_pushdown_with_temporal_and_case_context,
    rewrite_with_temporal_case_and_tz_context as rewrite_pushdown_with_temporal_case_and_tz_context,
    rewrite_with_temporal_context as rewrite_pushdown_with_temporal_context,
    rewrite_with_timezone as rewrite_pushdown_with_timezone,
};
pub use temporal_pushdown::{
    lookup_windows_timezone, needs_mysql_tz_probe, needs_temporal_case_probe,
};
