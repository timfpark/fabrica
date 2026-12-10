use fabrica_core::telemetry::HostProfile;
use std::path::Path;

/// Detects the current execution environment profile (`os`, `arch`, `cpu_count`, `containerized`)
/// for ADR 0003 longitudinal build/test comparability.
pub fn detect_host_profile() -> HostProfile {
    let cpu_count = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);

    let containerized = Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::env::var("container").is_ok_and(|v| !v.trim().is_empty())
        || std::fs::read_to_string("/proc/1/cgroup").is_ok_and(|text| {
            text.contains("docker") || text.contains("containerd") || text.contains("kubepods")
        });

    HostProfile {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        cpu_count,
        containerized,
    }
}
