use super::{BenchRecord, BenchStatus, BenchSuite};
use serde_json::json;

pub(crate) fn run(model: &str) -> BenchRecord {
    skipped_record(model, BenchSuite::Speed, "speed")
}

fn skipped_record(model: &str, suite: BenchSuite, case: &str) -> BenchRecord {
    BenchRecord {
        schema: 1,
        model: model.to_owned(),
        suite,
        case: case.to_owned(),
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
        let record = run("local/m");

        assert_eq!(record.model, "local/m");
        assert_eq!(record.status, BenchStatus::Skipped);
    }
}
