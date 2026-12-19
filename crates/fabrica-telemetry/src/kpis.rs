pub mod active;
mod attribution;
mod capacity;
mod phases;
mod summary;
mod throughput;

use fabrica_core::telemetry_api::TelemetryStore;
use std::sync::Arc;

/// Read-only Factory Metrics queries (ADRs 0007 and 0018).
#[derive(Clone)]
pub struct KpisQueryService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }
}

fn normalize_filter(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests;
