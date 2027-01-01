//! Versioned endpoints grouped by the owning router.

mod cluster;
mod compute;
mod services;
mod storage;

// Method, path, credential, summary, request schema (empty for no body), response schema.
type Operation = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

pub(super) fn operations() -> impl Iterator<Item = Operation> {
    compute::COMPUTE
        .iter()
        .chain(services::SERVICES)
        .chain(cluster::CLUSTER)
        .chain(storage::STORAGE)
        .copied()
}
