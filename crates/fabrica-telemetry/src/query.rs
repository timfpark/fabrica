use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{PaginationQuery, TelemetryStoreError, TimeRangeQuery};

pub(crate) fn normalize_filter(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

pub(crate) fn normalize_opt_string(value: Option<&str>) -> Option<String> {
    normalize_filter(value).map(str::to_owned)
}

pub(crate) fn normalized_range(
    repo: Option<&str>,
    agent: Option<&str>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> TimeRangeQuery {
    TimeRangeQuery {
        repo: normalize_opt_string(repo),
        agent: normalize_opt_string(agent),
        from,
        to,
    }
}

pub(crate) fn validate_time_range(
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> Result<(), TelemetryStoreError> {
    if let (Some(from), Some(to)) = (from, to)
        && from > to
    {
        return Err(TelemetryStoreError::Validation(
            "`from` must not be later than `to`".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn pagination(limit: Option<usize>, cursor: Option<&str>) -> PaginationQuery {
    PaginationQuery {
        limit,
        cursor: normalize_opt_string(cursor),
    }
}
