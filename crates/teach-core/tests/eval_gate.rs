//! T081: cổng dấu vân tay (Constitution VI). Không chạy trong `cargo test` mặc định; bắt buộc ở bước kiểm tra phát hành:
//! `cargo test --test eval_gate`.
use teach_core::eval::{PASS_RATE, Report, fingerprint};

const HOW: &str = "run `teach eval --publish` on the company machine with the chosen default model";

#[test]
fn published_eval_matches_current_fingerprint() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/eval/last_result.json");
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("{path} is missing — {HOW}"));
    let r: Report =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path} is not a valid eval result ({e}) — {HOW}"));
    assert!(r.release_set, "last_result.json was not produced from the built-in set — {HOW}");
    assert!(!r.model_name.is_empty(), "last_result.json has no model name — {HOW}");
    assert_eq!(
        r.fingerprint,
        fingerprint(),
        "prompt / parser / redactor / candidates / eval set / grader changed since the last published eval — {HOW}"
    );
    let s = &r.scores;
    for (kind, v) in
        [("pick_element", s.pick_element), ("diagnose", s.diagnose), ("label_step", s.label_step), ("total", s.total)]
    {
        assert!(v >= PASS_RATE, "{kind} = {:.1}% < 90% — {HOW}", v * 100.0);
    }
}
