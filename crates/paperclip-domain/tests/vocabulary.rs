//! Domain vocabulary and invariant tests.
//!
//! These pin behavior an upstream client depends on: exact wire strings,
//! rejection of unknown statuses, identifier grammar, budget arithmetic,
//! and the single-assignee checkout predicate. Failure paths are tested
//! alongside happy paths on purpose.

use std::str::FromStr;

use paperclip_domain::{
    AdapterType, AgentStatus, ApprovalType, DomainError, HeartbeatRunStatus, Issue, IssuePriority,
    IssueStatus, budget_exceeded, format_issue_identifier, parse_issue_identifier,
};
use uuid::Uuid;

fn sample_issue() -> Issue {
    let stamp = time::OffsetDateTime::now_utc();
    Issue {
        id: Uuid::now_v7(),
        company_id: Uuid::now_v7(),
        project_id: None,
        goal_id: None,
        parent_id: None,
        title: "Ship the Rust port".to_owned(),
        description: None,
        visibility: "open".to_owned(),
        status: IssueStatus::Todo,
        priority: IssuePriority::High,
        assignee_agent_id: None,
        assignee_user_id: None,
        checkout_run_id: None,
        execution_run_id: None,
        identifier: Some("PAP-7".to_owned()),
        issue_number: Some(7),
        started_at: None,
        completed_at: None,
        cancelled_at: None,
        source_trust: None,
        conversation_agent_id: None,
        conversation_user_id: None,
        conversation_state: None,
        conversation_boundary_comment_id: None,
        conversation_session_generation: 0,
        created_at: stamp,
        updated_at: stamp,
    }
}

#[test]
fn issue_status_wire_strings_match_upstream() {
    let cases = [
        (IssueStatus::Backlog, "backlog"),
        (IssueStatus::Todo, "todo"),
        (IssueStatus::InProgress, "in_progress"),
        (IssueStatus::InReview, "in_review"),
        (IssueStatus::Done, "done"),
        (IssueStatus::Blocked, "blocked"),
        (IssueStatus::Cancelled, "cancelled"),
    ];
    for (status, wire) in cases {
        assert_eq!(status.as_str(), wire);
        assert_eq!(IssueStatus::from_str(wire).expect("known status"), status);
        assert_eq!(status.to_string(), wire);
    }
    assert!(IssueStatus::Done.is_terminal());
    assert!(IssueStatus::Cancelled.is_terminal());
    assert!(!IssueStatus::InProgress.is_terminal());
}

#[test]
fn unknown_status_is_rejected_with_expected_list() {
    let err = IssueStatus::from_str("doing_stuff").expect_err("unknown status must fail");
    match err {
        DomainError::InvalidValue {
            kind,
            value,
            expected,
        } => {
            assert_eq!(kind, "IssueStatus");
            assert_eq!(value, "doing_stuff");
            assert!(
                expected.contains("in_progress"),
                "lists vocabulary: {expected}"
            );
        }
        other => panic!("unexpected error variant: {other:?}"),
    }
    // Case-sensitive on purpose: upstream wire values are lowercase.
    assert!(AgentStatus::from_str("ACTIVE").is_err());
    assert!(ApprovalType::from_str("hire_agent").is_ok());
    assert!(HeartbeatRunStatus::from_str("timed_out").is_ok());
}

#[test]
fn adapter_type_accepts_registered_extensions_and_rejects_blank() {
    let known = AdapterType::new("claude_local").expect("built-in adapter");
    assert!(known.is_known());
    let extension = AdapterType::new("acme_custom_agent").expect("extension adapter");
    assert!(!extension.is_known());
    assert_eq!(extension.as_str(), "acme_custom_agent");
    assert!(AdapterType::new("   ").is_err());
    assert!(AdapterType::new("").is_err());
    assert!(AdapterType::new("x; rm -rf /").is_err());
    assert!(AdapterType::new("  padded  ").is_err());
    // Serde path validates too: blank string must not deserialize.
    assert!(serde_json::from_value::<AdapterType>(serde_json::json!("   ")).is_err());
}

#[test]
fn issue_identifier_round_trips_and_rejects_malformed() {
    assert_eq!(format_issue_identifier("PAP", 12).expect("valid"), "PAP-12");
    assert!(format_issue_identifier("pap", 12).is_err());
    assert!(format_issue_identifier("PAP", 0).is_err());
    assert_eq!(
        parse_issue_identifier("PAP-12").expect("valid identifier"),
        ("PAP".to_owned(), 12)
    );
    assert_eq!(
        parse_issue_identifier("A1-3").expect("digit suffix prefix"),
        ("A1".to_owned(), 3)
    );
    for bad in ["PAP12", "PAP-", "-12", "PAP-0", "PAP--1", "pap-12", "PAP-x"] {
        assert!(parse_issue_identifier(bad).is_err(), "must reject {bad:?}");
    }
}

#[test]
fn budget_exceeded_uses_sub_cent_precision() {
    // Limit 1000 cents = 10_000_000_000 sub-cent units (10^7 per cent).
    assert!(
        !budget_exceeded(0, i64::MAX),
        "zero limit disables the axis"
    );
    assert!(!budget_exceeded(1000, 9_999_999_999));
    assert!(budget_exceeded(1000, 10_000_000_000));
    assert!(budget_exceeded(1000, 10_000_000_001));
    assert!(!budget_exceeded(-5, i64::MAX));
}

#[test]
fn checkout_predicate_enforces_single_assignee_lock() {
    let agent = Uuid::now_v7();
    let other = Uuid::now_v7();
    let mut issue = sample_issue();
    issue.assignee_agent_id = Some(agent);

    assert!(issue.may_checkout_by(agent), "assignee may check out");
    assert!(!issue.may_checkout_by(other), "non-assignee may not");
    assert!(!issue.is_locked());

    issue.checkout_run_id = Some(Uuid::now_v7());
    assert!(
        !issue.may_checkout_by(agent),
        "locked issue refuses checkout"
    );
    assert!(issue.is_locked());

    issue.checkout_run_id = None;
    issue.execution_run_id = Some(Uuid::now_v7());
    assert!(
        !issue.may_checkout_by(agent),
        "executing issue refuses checkout"
    );

    issue.execution_run_id = None;
    issue.status = IssueStatus::Done;
    assert!(
        !issue.may_checkout_by(agent),
        "terminal issue refuses checkout"
    );

    issue.status = IssueStatus::InReview;
    issue.execution_run_id = None;
    assert!(
        !issue.may_checkout_by(agent),
        "in_review is never checkable"
    );

    issue.status = IssueStatus::Todo;
    issue.assignee_agent_id = None;
    issue.assignee_user_id = Some("user-1".to_owned());
    assert!(
        !issue.may_checkout_by(agent),
        "human-assigned issue refuses agent checkout"
    );
}

#[test]
fn serde_round_trip_preserves_wire_shape() {
    let mut issue = sample_issue();
    issue.assignee_agent_id = Some(Uuid::now_v7());
    let json = serde_json::to_value(&issue).expect("serialize issue");
    assert_eq!(json["status"], "todo");
    assert_eq!(json["priority"], "high");
    assert_eq!(json["title"], "Ship the Rust port");
    let back: Issue = serde_json::from_value(json).expect("deserialize issue");
    assert_eq!(back, issue);
}

#[test]
fn timestamps_serialize_as_rfc3339_strings_not_arrays() {
    let mut issue = sample_issue();
    issue.assignee_agent_id = Some(Uuid::now_v7());
    let json = serde_json::to_value(&issue).expect("serialize issue");
    let created = json["createdAt"].as_str().expect("createdAt is a string");
    assert!(created.contains('T'), "RFC3339 shape: {created}");
    assert!(!created.contains('['), "not an array: {created}");
    // Upstream-shaped fixture must deserialize.
    let fixture: Issue = serde_json::from_value(serde_json::json!({
        "id": issue.id.to_string(),
        "companyId": issue.company_id.to_string(),
        "title": "Fixture",
        "status": "todo",
        "priority": "medium",
        "createdAt": "2026-01-02T03:04:05Z",
        "updatedAt": "2026-01-02T03:04:05Z"
    }))
    .expect("upstream-shaped JSON parses");
    assert_eq!(fixture.title, "Fixture");
}

#[test]
fn spent_wire_field_is_cents_not_sub_cents() {
    let raw = serde_json::json!({
        "id": Uuid::now_v7().to_string(),
        "name": "Acme",
        "status": "active",
        "issuePrefix": "ACM",
        "issueCounter": 0,
        "budgetMonthlyCents": 1000,
        "spentMonthlyCents": 0.5,
        "requireBoardApprovalForNewAgents": false,
        "createdAt": "2026-01-02T03:04:05Z",
        "updatedAt": "2026-01-02T03:04:05Z"
    });
    let company: paperclip_domain::Company = serde_json::from_value(raw).expect("company parses");
    assert_eq!(
        company.spent_sub_cents, 5_000_000,
        "0.5 cents = 5e6 sub-cents"
    );
    let back = serde_json::to_value(&company).expect("serialize company");
    assert_eq!(back["spentMonthlyCents"].as_f64(), Some(0.5));
}
