use std::sync::{Arc, Mutex};

use afterlife_core::{
    Actor, ArtifactKind, CommandId, DistrictId, EngineCommand, JobLocation, OwnerId,
};
use afterlife_protocol::{
    CommandEnvelope, LinearOAuthToken, LinearSyncStore, WorkspaceStore,
};
use afterlife_storage::{InMemoryEventBus, SqliteLinearStore, SqliteWorkspaceStore};

use crate::linear::{
    client::{
        LinearApi, LinearApiError, LinearComment, LinearIssue, LinearIssueState,
        LinearTokenResponse, LinearViewer, OPEN_ASSIGNED_ISSUES_QUERY,
    },
    sync::{
        EXCLUDED_LINEAR_STATE_TYPES, LinearSyncContext, is_excluded_linear_state, sync_owner_once,
    },
};

struct BacklogMockState {
    open_issues: Vec<LinearIssue>,
    issue_states: Vec<LinearIssueState>,
}

struct BacklogMockApi {
    state: Mutex<BacklogMockState>,
}

impl BacklogMockApi {
    fn new(open_issues: Vec<LinearIssue>) -> Self {
        Self {
            state: Mutex::new(BacklogMockState {
                open_issues,
                issue_states: Vec::new(),
            }),
        }
    }

    fn set_open_and_states(
        &self,
        open_issues: Vec<LinearIssue>,
        issue_states: Vec<LinearIssueState>,
    ) {
        let mut st = self.state.lock().unwrap();
        st.open_issues = open_issues;
        st.issue_states = issue_states;
    }
}

impl LinearApi for BacklogMockApi {
    fn exchange_code(
        &self,
        _client_id: &str,
        _client_secret: Option<&str>,
        _code: &str,
        _redirect_uri: &str,
        _code_verifier: &str,
    ) -> Result<LinearTokenResponse, LinearApiError> {
        unreachable!()
    }

    fn refresh_token(
        &self,
        _client_id: &str,
        _client_secret: Option<&str>,
        _refresh_token: &str,
    ) -> Result<LinearTokenResponse, LinearApiError> {
        unreachable!()
    }

    fn fetch_viewer(&self, _access_token: &str) -> Result<LinearViewer, LinearApiError> {
        Ok(LinearViewer {
            id: "v-1".into(),
            name: "Alice".into(),
            email: None,
        })
    }

    fn fetch_open_assigned_issues(
        &self,
        _access_token: &str,
    ) -> Result<(LinearViewer, Vec<LinearIssue>), LinearApiError> {
        let st = self.state.lock().unwrap();
        Ok((
            LinearViewer {
                id: "v-1".into(),
                name: "Alice".into(),
                email: None,
            },
            st.open_issues.clone(),
        ))
    }

    fn fetch_issue_states(
        &self,
        _access_token: &str,
        issue_ids: &[String],
    ) -> Result<Vec<LinearIssueState>, LinearApiError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .issue_states
            .iter()
            .filter(|s| issue_ids.contains(&s.id))
            .cloned()
            .collect())
    }

    fn create_comment(
        &self,
        _access_token: &str,
        issue_id: &str,
        body: &str,
    ) -> Result<LinearComment, LinearApiError> {
        Ok(LinearComment {
            id: format!("mock-out-{issue_id}"),
            body: body.to_string(),
            url: format!("https://linear.app/acme/issue/{issue_id}#comment-out"),
            created_at: "2026-12-01T00:00:00Z".into(),
            author_name: Some("Afterlife".into()),
        })
    }
}

fn issue_with_state(id: &str, ident: &str, state_name: &str, state_type: &str) -> LinearIssue {
    LinearIssue {
        id: id.into(),
        identifier: ident.into(),
        title: format!("Task {ident}"),
        description: Some(format!("Details for {ident}")),
        url: format!("https://linear.app/acme/issue/{ident}"),
        state_name: state_name.into(),
        state_type: state_type.into(),
        comments: vec![],
    }
}

#[test]
fn graphql_open_issues_query_excludes_every_excluded_state_type() {
    for state_type in EXCLUDED_LINEAR_STATE_TYPES {
        let quoted = format!("\"{state_type}\"");
        assert!(
            OPEN_ASSIGNED_ISSUES_QUERY.contains(&quoted),
            "OPEN_ASSIGNED_ISSUES_QUERY missing excluded state type {quoted}"
        );
    }

    assert!(is_excluded_linear_state("triage", "Triage"));
    assert!(is_excluded_linear_state("backlog", "Unestimated"));
    assert!(is_excluded_linear_state("Backlog", "Icebox"));
    assert!(is_excluded_linear_state("completed", "Done"));
    assert!(is_excluded_linear_state("canceled", "Canceled"));
    assert!(is_excluded_linear_state("cancelled", "Cancelled"));
    assert!(!is_excluded_linear_state("unstarted", "Todo"));
    assert!(!is_excluded_linear_state("started", "In Progress"));
    assert!(!is_excluded_linear_state("started", "In Review"));
}

#[test]
fn backlog_and_triage_are_excluded_auto_archived_and_requeued_cleanly_on_promotion() {
    let owner_id = OwnerId::from("local-owner");
    let store: Arc<dyn WorkspaceStore> = Arc::new(SqliteWorkspaceStore::open_in_memory().unwrap());
    let linear: Arc<dyn LinearSyncStore> = Arc::new(SqliteLinearStore::open_in_memory().unwrap());
    let event_bus = Arc::new(InMemoryEventBus::new(64));

    let api = Arc::new(BacklogMockApi::new(vec![
        issue_with_state("iss-backlog", "ENG-10", "Unestimated", "backlog"),
        issue_with_state("iss-triage", "ENG-11", "Triage", "triage"),
        issue_with_state("iss-todo", "ENG-12", "Todo", "unstarted"),
        issue_with_state("iss-started", "ENG-13", "In Progress", "started"),
        issue_with_state("iss-human-arch", "ENG-14", "Todo", "unstarted"),
    ]));

    linear
        .save_token(&LinearOAuthToken {
            owner_id: owner_id.clone(),
            client_id: "c-1".into(),
            client_secret: None,
            access_token: "acc-1".into(),
            refresh_token: None,
            expires_at_ms: None,
            scope: "read,comments:create".into(),
            viewer_id: None,
            viewer_name: None,
            viewer_email: None,
            default_district_id: None,
            updated_at_ms: 1_000,
        })
        .unwrap();

    let ctx = LinearSyncContext {
        store: store.clone(),
        linear: linear.clone(),
        event_bus,
        api: api.clone(),
        refresh_lock: Arc::new(Mutex::new(())),
    };
    let now = 2_000_000_000_000u64;

    let r1 = sync_owner_once(&ctx, &owner_id, now).unwrap();
    assert_eq!(r1.open_issues_seen, 3);
    assert_eq!(r1.jobs_created, 3);
    assert!(linear.find_link_by_issue(&owner_id, "iss-backlog").unwrap().is_none());
    assert!(linear.find_link_by_issue(&owner_id, "iss-triage").unwrap().is_none());

    let job_todo_1 = linear
        .find_link_by_issue(&owner_id, "iss-todo")
        .unwrap()
        .unwrap()
        .job_id;
    let job_started = linear
        .find_link_by_issue(&owner_id, "iss-started")
        .unwrap()
        .unwrap()
        .job_id;
    let job_human_arch = linear
        .find_link_by_issue(&owner_id, "iss-human-arch")
        .unwrap()
        .unwrap()
        .job_id;

    let human = Actor::local_human(owner_id.clone());
    store
        .execute_command(CommandEnvelope {
            command_id: CommandId::from("assign-started"),
            actor: human.clone(),
            command: EngineCommand::AssignJobToDistrict {
                job_id: job_started.clone(),
                district_id: DistrictId::from("DIST-001"),
                expected_revision: None,
                at: now + 10,
            },
        })
        .unwrap();
    store
        .execute_command(CommandEnvelope {
            command_id: CommandId::from("human-archive-open"),
            actor: human,
            command: EngineCommand::ArchiveJob {
                job_id: job_human_arch.clone(),
                reason: Some("Human archived open todo".into()),
                expected_revision: None,
                fencing_token: None,
                at: now + 20,
            },
        })
        .unwrap();

    api.set_open_and_states(
        vec![issue_with_state("iss-human-arch", "ENG-14", "Todo", "unstarted")],
        vec![
            LinearIssueState {
                id: "iss-todo".into(),
                state_name: "Unestimated".into(),
                state_type: "backlog".into(),
                archived: false,
            },
            LinearIssueState {
                id: "iss-started".into(),
                state_name: "Triage".into(),
                state_type: "triage".into(),
                archived: false,
            },
        ],
    );

    let r2 = sync_owner_once(&ctx, &owner_id, now + 1_000).unwrap();
    assert_eq!(r2.jobs_created, 0);
    assert_eq!(r2.jobs_archived, 2);

    let snap2 = store.load_workspace(&owner_id).unwrap();
    assert!(matches!(
        snap2.engine.find_job(&job_todo_1).unwrap().location,
        JobLocation::Archived
    ));
    assert!(matches!(
        snap2.engine.find_job(&job_started).unwrap().location,
        JobLocation::Archived
    ));
    assert!(matches!(
        snap2.engine.find_job(&job_human_arch).unwrap().location,
        JobLocation::Archived
    ));
    assert!(linear.find_link_by_issue(&owner_id, "iss-todo").unwrap().is_none());
    assert!(linear.find_link_by_issue(&owner_id, "iss-started").unwrap().is_none());
    assert!(linear.find_link_by_issue(&owner_id, "iss-human-arch").unwrap().is_some());

    api.set_open_and_states(
        vec![
            issue_with_state("iss-todo", "ENG-12", "Todo", "unstarted"),
            issue_with_state("iss-human-arch", "ENG-14", "Todo", "unstarted"),
        ],
        vec![],
    );

    let r3 = sync_owner_once(&ctx, &owner_id, now + 2_000).unwrap();
    assert_eq!(r3.jobs_created, 1);
    let job_todo_2 = linear
        .find_link_by_issue(&owner_id, "iss-todo")
        .unwrap()
        .unwrap()
        .job_id;
    assert_ne!(job_todo_2, job_todo_1);

    let snap3 = store.load_workspace(&owner_id).unwrap();
    let active_job_2 = snap3.engine.find_job(&job_todo_2).unwrap();
    assert!(matches!(active_job_2.location, JobLocation::Queue));
    assert!(active_job_2.raw_input.contains("State: Todo"));
    assert!(active_job_2.artifacts.iter().any(|a| {
        a.kind == ArtifactKind::Issue && a.uri == "https://linear.app/acme/issue/ENG-12"
    }));
    assert_eq!(
        linear
            .find_link_by_issue(&owner_id, "iss-human-arch")
            .unwrap()
            .unwrap()
            .job_id,
        job_human_arch
    );

    api.set_open_and_states(
        vec![],
        vec![LinearIssueState {
            id: "iss-todo".into(),
            state_name: "Backlog".into(),
            state_type: "backlog".into(),
            archived: false,
        }],
    );
    let r4 = sync_owner_once(&ctx, &owner_id, now + 3_000).unwrap();
    assert_eq!(r4.jobs_archived, 1);
    assert!(linear.find_link_by_issue(&owner_id, "iss-todo").unwrap().is_none());

    api.set_open_and_states(
        vec![issue_with_state("iss-todo", "ENG-12", "In Progress", "started")],
        vec![],
    );
    let r5 = sync_owner_once(&ctx, &owner_id, now + 4_000).unwrap();
    assert_eq!(r5.jobs_created, 1);
    let job_todo_3 = linear
        .find_link_by_issue(&owner_id, "iss-todo")
        .unwrap()
        .unwrap()
        .job_id;
    assert_ne!(job_todo_3, job_todo_1);
    assert_ne!(job_todo_3, job_todo_2);
    let snap5 = store.load_workspace(&owner_id).unwrap();
    assert!(matches!(
        snap5.engine.find_job(&job_todo_3).unwrap().location,
        JobLocation::Queue
    ));
}
