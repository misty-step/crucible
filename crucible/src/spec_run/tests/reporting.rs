use super::*;
#[test]
fn eval_report_title_prefers_the_declared_title_over_task() {
    let spec = minimal_spec(Some("Human display name"), "code-review");
    assert_eq!(eval_report_title(&spec, "fallback"), "Human display name");
}

#[test]
fn eval_report_title_falls_back_to_task_when_no_title_is_declared() {
    let spec = minimal_spec(None, "code-review");
    assert_eq!(eval_report_title(&spec, "fallback"), "code-review");
}

#[test]
fn eval_report_title_falls_back_to_the_named_default_when_neither_is_set() {
    let spec = minimal_spec(None, "");
    assert_eq!(
        eval_report_title(&spec, "Declared eval spec"),
        "Declared eval spec"
    );
}

#[test]
fn eval_report_title_ignores_a_blank_declared_title() {
    let spec = minimal_spec(Some("   "), "code-review");
    assert_eq!(eval_report_title(&spec, "fallback"), "code-review");
}

#[test]
fn truncate_for_summary_leaves_short_text_untouched() {
    assert_eq!(truncate_for_summary("hello harbor", 2000), "hello harbor");
}

#[test]
fn truncate_for_summary_truncates_and_marks_long_text() {
    let long = "a".repeat(50);
    let truncated = truncate_for_summary(&long, 10);
    assert_eq!(truncated, format!("{}\n...[truncated]", "a".repeat(10)));
}
