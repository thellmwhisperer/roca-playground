//! Database scope widening predicates matching `roca-playground/internal/service/scope.go`
//! byte-for-byte.

use crate::core::db::{
    DEGRADED_EXECUTION, DEGRADED_INVALID_SQL, DEGRADED_TIMEOUT, PATH_ASK, PATH_REFUSED,
    PATH_UNRESOLVED, QueryResult,
};

pub fn insufficient_answer(res: &QueryResult) -> bool {
    if matches!(res.path.as_str(), PATH_ASK | PATH_REFUSED | PATH_UNRESOLVED) {
        return false;
    }
    if widening_blocked_by_degradation(&res.degraded) {
        return false;
    }
    res.row_count == 0
}

pub fn widening_blocked_by_degradation(degraded: &str) -> bool {
    matches!(
        degraded,
        DEGRADED_INVALID_SQL | DEGRADED_EXECUTION | DEGRADED_TIMEOUT
    )
}

pub fn widen_reply(text: &str) -> bool {
    text.trim() == "WIDEN"
}

pub fn can_widen_after_interpretation(res: &QueryResult, text: &str) -> bool {
    !res.unused_databases.is_empty()
        && !widening_blocked_by_degradation(&res.degraded)
        && widen_reply(text)
}
