use super::{BenchRecord, BenchStatus, BenchSuite};
use serde_json::json;

pub(crate) fn run(model: &str) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite: BenchSuite::Generic,
        case: "generic".to_owned(),
        status: BenchStatus::Skipped,
        metrics: json!({}),
        started_at: String::new(),
        wall_s: 0.0,
        detail: "suite is not implemented".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::services::bench::BenchStatus;

    #[test]
    fn run__returns_a_skipped_record() {
        assert_eq!(run("local/m").status, BenchStatus::Skipped);
    }
}
