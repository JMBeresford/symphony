//! Issue tracker integration for GitHub Projects v2 (SPEC §8 / §11).
//!
//! The adapter intentionally returns all project issues from
//! [`IssueTracker::fetch_candidate_issues`]; orchestration applies active-state and
//! label eligibility filters. Query construction and GraphQL transport are isolated so
//! schema drift (especially dependencies) can be reviewed and tested without live API
//! calls.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::config::TrackerConfig;
use crate::domain::{BlockerRef, Issue};

const PAGE_SIZE: u64 = 50;
const FIELD_VALUE_PAGE_SIZE: u64 = 50;
const LABEL_PAGE_SIZE: u64 = 50;
// Blocker sub-queries are nested several connections deep, so `blockedBy` uses a small
// page size to stay under GitHub's GraphQL node-count limit (500,000). The deepest path
// is items × blockedBy × projectItems × fieldValues; the nested projectItems/fieldValues
// page sizes are kept small (literals `5`/`10`) directly in the query fragments below.
const BLOCKER_PAGE_SIZE: u64 = 10;

/// Errors raised by tracker implementations (SPEC §11.4).
#[derive(Debug, thiserror::Error)]
pub enum TrackerError {
    #[error("unsupported_tracker_kind: '{0}' (supported: github)")]
    UnsupportedTrackerKind(String),

    #[error("missing_tracker_api_key: tracker token is empty")]
    MissingTrackerToken,

    #[error(
        "missing_tracker_owner_or_project: tracker.owner and tracker.project_number are required"
    )]
    MissingOwnerOrProject,

    #[error("api_request: {0}")]
    ApiRequest(#[from] reqwest::Error),

    #[error("api_status: status={status} body={body}")]
    ApiStatus { status: u16, body: String },

    #[error("graphql_errors: {0}")]
    GraphqlErrors(String),

    #[error("unknown_payload: {0}")]
    UnknownPayload(String),

    #[error("missing_end_cursor: pageInfo.hasNextPage=true but pageInfo.endCursor is null")]
    MissingEndCursor,
}

/// Transport seam for executing GitHub GraphQL requests.
pub trait GraphQLTransport: Send + Sync {
    fn execute(
        &self,
        query: &str,
        variables: Value,
    ) -> impl std::future::Future<Output = Result<Value, TrackerError>> + Send;
}

/// Reqwest-backed GraphQL transport for GitHub's API.
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    endpoint: String,
    token: String,
}

impl ReqwestTransport {
    pub fn new(
        endpoint: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self, TrackerError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            client,
            endpoint: endpoint.into(),
            token: token.into(),
        })
    }
}

impl GraphQLTransport for ReqwestTransport {
    async fn execute(&self, query: &str, variables: Value) -> Result<Value, TrackerError> {
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.token)
            .header(reqwest::header::USER_AGENT, "symphony")
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .await?;

        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(TrackerError::ApiStatus {
                status: status.as_u16(),
                body,
            });
        }

        let value: Value = serde_json::from_str(&body).map_err(|err| {
            TrackerError::UnknownPayload(format!("failed to parse GraphQL response JSON: {err}"))
        })?;
        if value.get("errors").is_some() {
            return Err(TrackerError::GraphqlErrors(body));
        }
        Ok(value)
    }
}

/// Tracker operations used by orchestration (SPEC §11.1).
pub trait IssueTracker: Send + Sync {
    fn fetch_candidate_issues(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<Issue>, TrackerError>> + Send;
    fn fetch_issues_by_states(
        &self,
        states: &[String],
    ) -> impl std::future::Future<Output = Result<Vec<Issue>, TrackerError>> + Send;
    fn fetch_issue_states_by_ids(
        &self,
        ids: &[String],
    ) -> impl std::future::Future<Output = Result<Vec<Issue>, TrackerError>> + Send;
}

/// GitHub Projects v2 tracker adapter.
#[derive(Debug, Clone)]
pub struct GithubProjectsTracker<T: GraphQLTransport> {
    config: TrackerConfig,
    transport: T,
}

impl GithubProjectsTracker<ReqwestTransport> {
    pub fn from_config(config: TrackerConfig) -> Result<Self, TrackerError> {
        validate_config(&config)?;
        let transport = ReqwestTransport::new(config.endpoint.clone(), config.token.clone())?;
        Ok(Self { config, transport })
    }
}

impl<T: GraphQLTransport> GithubProjectsTracker<T> {
    pub fn new(config: TrackerConfig, transport: T) -> Result<Self, TrackerError> {
        validate_config(&config)?;
        Ok(Self { config, transport })
    }

    pub fn config(&self) -> &TrackerConfig {
        &self.config
    }
}

impl<T: GraphQLTransport> IssueTracker for GithubProjectsTracker<T> {
    async fn fetch_candidate_issues(&self) -> Result<Vec<Issue>, TrackerError> {
        self.fetch_project_issues().await
    }

    async fn fetch_issues_by_states(&self, states: &[String]) -> Result<Vec<Issue>, TrackerError> {
        if states.is_empty() {
            return Ok(Vec::new());
        }

        let wanted: Vec<String> = states.iter().map(|s| s.trim().to_lowercase()).collect();
        Ok(self
            .fetch_project_issues()
            .await?
            .into_iter()
            .filter(|issue| {
                wanted
                    .iter()
                    .any(|state| state == &issue.state.trim().to_lowercase())
            })
            .collect())
    }

    async fn fetch_issue_states_by_ids(&self, ids: &[String]) -> Result<Vec<Issue>, TrackerError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let variables = json!({
            "ids": ids,
            "fieldValuePageSize": FIELD_VALUE_PAGE_SIZE,
            "labelPageSize": LABEL_PAGE_SIZE,
            "blockerPageSize": BLOCKER_PAGE_SIZE,
        });
        let response = self
            .transport
            .execute(issue_nodes_query(), variables)
            .await
            .and_then(check_graphql_errors)?;
        let nodes = response
            .pointer("/data/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| TrackerError::UnknownPayload("missing data.nodes array".to_string()))?;

        let mut issues = Vec::new();
        for node in nodes {
            if node.is_null() || node.get("__typename").and_then(Value::as_str) != Some("Issue") {
                continue;
            }
            issues.push(normalize_issue_node(node, &self.config)?);
        }
        Ok(issues)
    }
}

impl<T: GraphQLTransport> GithubProjectsTracker<T> {
    async fn fetch_project_issues(&self) -> Result<Vec<Issue>, TrackerError> {
        let owner = self
            .config
            .owner
            .as_deref()
            .ok_or(TrackerError::MissingOwnerOrProject)?;
        let number = self
            .config
            .project_number
            .ok_or(TrackerError::MissingOwnerOrProject)?;
        let mut after: Option<String> = None;
        let mut issues = Vec::new();

        loop {
            let variables = json!({
                "owner": owner,
                "number": number,
                "first": PAGE_SIZE,
                "after": after,
                "fieldValuePageSize": FIELD_VALUE_PAGE_SIZE,
                "labelPageSize": LABEL_PAGE_SIZE,
                "blockerPageSize": BLOCKER_PAGE_SIZE,
            });
            let response = self
                .transport
                .execute(project_items_query(), variables)
                .await
                .and_then(check_graphql_errors)?;
            let items = project_items_connection(&response)?;
            let nodes = items
                .get("nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    TrackerError::UnknownPayload("missing project items nodes".to_string())
                })?;
            for item in nodes {
                if let Some(issue) = normalize_project_item(item, &self.config)? {
                    issues.push(issue);
                }
            }

            let page_info = items
                .get("pageInfo")
                .ok_or_else(|| TrackerError::UnknownPayload("missing pageInfo".to_string()))?;
            let has_next = page_info
                .get("hasNextPage")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    TrackerError::UnknownPayload("missing pageInfo.hasNextPage".to_string())
                })?;
            if !has_next {
                break;
            }
            after = page_info
                .get("endCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if after.is_none() {
                return Err(TrackerError::MissingEndCursor);
            }
        }

        Ok(issues)
    }
}

fn validate_config(config: &TrackerConfig) -> Result<(), TrackerError> {
    match config.kind.as_deref().map(str::trim) {
        Some(kind) if kind.eq_ignore_ascii_case("github") => {}
        Some(kind) => return Err(TrackerError::UnsupportedTrackerKind(kind.to_string())),
        None => return Err(TrackerError::UnsupportedTrackerKind("".to_string())),
    }
    if config.token.trim().is_empty() {
        return Err(TrackerError::MissingTrackerToken);
    }
    if config.owner.as_deref().unwrap_or("").trim().is_empty() || config.project_number.is_none() {
        return Err(TrackerError::MissingOwnerOrProject);
    }
    Ok(())
}

fn check_graphql_errors(value: Value) -> Result<Value, TrackerError> {
    if value.get("errors").is_some() {
        Err(TrackerError::GraphqlErrors(value.to_string()))
    } else {
        Ok(value)
    }
}

fn project_items_connection(response: &Value) -> Result<&Value, TrackerError> {
    let owner = ["/data/organization", "/data/user"]
        .into_iter()
        .filter_map(|path| response.pointer(path))
        .find(|value| !value.is_null())
        .ok_or_else(|| TrackerError::UnknownPayload("missing owner project lookup".to_string()))?;
    let project = owner
        .get("projectV2")
        .ok_or_else(|| TrackerError::UnknownPayload("missing projectV2".to_string()))?;
    project
        .get("items")
        .ok_or_else(|| TrackerError::UnknownPayload("missing projectV2.items".to_string()))
}

fn normalize_project_item(
    item: &Value,
    config: &TrackerConfig,
) -> Result<Option<Issue>, TrackerError> {
    let content = match item.get("content") {
        Some(content) if content.get("__typename").and_then(Value::as_str) == Some("Issue") => {
            content
        }
        _ => return Ok(None),
    };
    let fields = project_field_values(item);
    normalize_issue_with_fields(content, config, fields)
}

fn normalize_issue_node(node: &Value, config: &TrackerConfig) -> Result<Issue, TrackerError> {
    let fields = node
        .pointer("/projectItems/nodes")
        .and_then(Value::as_array)
        .and_then(|items| matching_project_item(items, config))
        .and_then(project_field_values);
    normalize_issue_with_fields(node, config, fields)?.ok_or_else(|| {
        TrackerError::UnknownPayload("nodes query returned a non-Issue payload".to_string())
    })
}

fn matching_project_item<'a>(items: &'a [Value], config: &TrackerConfig) -> Option<&'a Value> {
    let project_number = config.project_number?;
    let owner = config.owner.as_deref()?.trim().to_lowercase();
    items
        .iter()
        .find(|item| {
            let number = item.pointer("/project/number").and_then(Value::as_u64);
            let login = item
                .pointer("/project/owner/login")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_lowercase());
            number == Some(project_number) && login.as_deref() == Some(owner.as_str())
        })
        .or_else(|| items.first())
}

fn normalize_issue_with_fields(
    issue: &Value,
    config: &TrackerConfig,
    fields: Option<&[Value]>,
) -> Result<Option<Issue>, TrackerError> {
    if issue.get("__typename").and_then(Value::as_str) != Some("Issue") {
        return Ok(None);
    }

    let id = required_string(issue, "id")?.to_string();
    let number = required_u64(issue, "number")?;
    let title = required_string(issue, "title")?.to_string();
    let repository = issue
        .get("repository")
        .ok_or_else(|| TrackerError::UnknownPayload("missing issue.repository".to_string()))?;
    let repo = required_string(repository, "name")?;
    let repo_owner = required_string(
        repository
            .get("owner")
            .ok_or_else(|| TrackerError::UnknownPayload("missing repository.owner".to_string()))?,
        "login",
    )?;
    let fields = fields.unwrap_or(&[]);
    let state = single_select_value(fields, &config.status_field).unwrap_or_default();
    let priority =
        single_select_value(fields, &config.priority_field).and_then(|v| parse_priority(&v));

    Ok(Some(Issue {
        id,
        identifier: issue_identifier(repo_owner, repo, number),
        title,
        description: optional_string(issue, "body"),
        priority,
        state,
        branch_name: None,
        url: optional_string(issue, "url"),
        labels: normalize_labels(issue.pointer("/labels/nodes")),
        blocked_by: normalize_blockers(issue, config),
        created_at: optional_datetime(issue, "createdAt")?,
        updated_at: optional_datetime(issue, "updatedAt")?,
    }))
}

fn project_field_values(item: &Value) -> Option<&[Value]> {
    item.pointer("/fieldValues/nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn single_select_value(fields: &[Value], field_name: &str) -> Option<String> {
    let wanted = field_name.trim().to_lowercase();
    fields.iter().find_map(|field_value| {
        let current = field_value
            .pointer("/field/name")
            .or_else(|| field_value.get("fieldName"))
            .and_then(Value::as_str)?
            .trim()
            .to_lowercase();
        if current == wanted {
            field_value
                .get("name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        }
    })
}

fn parse_priority(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let leading_digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !leading_digits.is_empty() {
        return leading_digits.parse().ok();
    }

    let mut chars = trimmed.chars();
    if matches!(chars.next(), Some('p' | 'P')) {
        let p_digits: String = chars.take_while(|c| c.is_ascii_digit()).collect();
        if !p_digits.is_empty() {
            return p_digits.parse().ok();
        }
    }

    let first_digits: String = trimmed
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if first_digits.is_empty() {
        None
    } else {
        first_digits.parse().ok()
    }
}

fn normalize_labels(labels: Option<&Value>) -> Vec<String> {
    labels
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|node| node.get("name").and_then(Value::as_str))
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .collect()
}

fn normalize_blockers(issue: &Value, config: &TrackerConfig) -> Vec<BlockerRef> {
    issue
        .pointer("/blockedBy/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|node| node.get("__typename").and_then(Value::as_str) == Some("Issue"))
        .map(|node| {
            let identifier = blocker_identifier(node);
            let project_state = node
                .pointer("/projectItems/nodes")
                .and_then(Value::as_array)
                .and_then(|items| matching_project_item(items, config))
                .and_then(project_field_values)
                .and_then(|fields| single_select_value(fields, &config.status_field));
            let fallback_state = optional_string(node, "state");
            BlockerRef {
                id: optional_string(node, "id"),
                identifier,
                state: project_state.or(fallback_state),
            }
        })
        .collect()
}

fn blocker_identifier(node: &Value) -> Option<String> {
    let number = node.get("number").and_then(Value::as_u64)?;
    let repository = node.get("repository")?;
    let repo = repository.get("name").and_then(Value::as_str)?;
    let owner = repository.pointer("/owner/login").and_then(Value::as_str)?;
    Some(issue_identifier(owner, repo, number))
}

fn issue_identifier(owner: &str, repo: &str, number: u64) -> String {
    format!("{owner}/{repo}#{number}")
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str, TrackerError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| TrackerError::UnknownPayload(format!("missing string field {key}")))
}

fn required_u64(value: &Value, key: &str) -> Result<u64, TrackerError> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| TrackerError::UnknownPayload(format!("missing integer field {key}")))
}

fn optional_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn optional_datetime(value: &Value, key: &str) -> Result<Option<DateTime<Utc>>, TrackerError> {
    let Some(raw) = value.get(key).and_then(Value::as_str) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| Some(dt.with_timezone(&Utc)))
        .map_err(|err| TrackerError::UnknownPayload(format!("invalid {key}: {err}")))
}

/// Query all items from a GitHub Projects v2 board, trying both organization and user owner lookups.
pub fn project_items_query() -> &'static str {
    // Blockers use GitHub's Issue.blockedBy connection. This field is
    // isolated here because GitHub's dependencies schema may drift (SPEC §11.2).
    r#"
query SymphonyProjectItems(
  $owner: String!,
  $number: Int!,
  $first: Int!,
  $after: String,
  $fieldValuePageSize: Int!,
  $labelPageSize: Int!,
  $blockerPageSize: Int!
) {
  organization(login: $owner) {
    projectV2(number: $number) {
      items(first: $first, after: $after) { ...SymphonyProjectItemsConnection }
    }
  }
  user(login: $owner) {
    projectV2(number: $number) {
      items(first: $first, after: $after) { ...SymphonyProjectItemsConnection }
    }
  }
}

fragment SymphonyProjectItemsConnection on ProjectV2ItemConnection {
  pageInfo { hasNextPage endCursor }
  nodes {
    fieldValues(first: $fieldValuePageSize) { nodes { ...SymphonyFieldValue } }
    content { ...SymphonyIssue }
  }
}

fragment SymphonyIssue on Issue {
  __typename
  id
  number
  title
  body
  url
  state
  createdAt
  updatedAt
  repository { name owner { login } }
  labels(first: $labelPageSize) { nodes { name } }
  blockedBy(first: $blockerPageSize) {
    nodes {
      __typename
      id
      number
      state
      repository { name owner { login } }
      projectItems(first: 5) {
        nodes {
          project { number owner { ... on Organization { login } ... on User { login } } }
          fieldValues(first: 10) { nodes { ...SymphonyFieldValue } }
        }
      }
    }
  }
}

fragment SymphonyFieldValue on ProjectV2ItemFieldValue {
  ... on ProjectV2ItemFieldSingleSelectValue {
    name
    field { ... on ProjectV2FieldCommon { name } }
  }
}
"#
}

/// Query normalized state data for specific GitHub Issue node IDs.
pub fn issue_nodes_query() -> &'static str {
    r#"
query SymphonyIssueNodes(
  $ids: [ID!]!,
  $fieldValuePageSize: Int!,
  $labelPageSize: Int!,
  $blockerPageSize: Int!
) {
  nodes(ids: $ids) {
    ... on Issue {
      ...SymphonyIssueWithProjectItems
    }
  }
}

fragment SymphonyIssueWithProjectItems on Issue {
  __typename
  id
  number
  title
  body
  url
  state
  createdAt
  updatedAt
  repository { name owner { login } }
  labels(first: $labelPageSize) { nodes { name } }
  projectItems(first: 5) {
    nodes {
      project { number owner { ... on Organization { login } ... on User { login } } }
      fieldValues(first: $fieldValuePageSize) { nodes { ...SymphonyFieldValue } }
    }
  }
  blockedBy(first: $blockerPageSize) {
    nodes {
      __typename
      id
      number
      state
      repository { name owner { login } }
      projectItems(first: 5) {
        nodes {
          project { number owner { ... on Organization { login } ... on User { login } } }
          fieldValues(first: 10) { nodes { ...SymphonyFieldValue } }
        }
      }
    }
  }
}

fragment SymphonyFieldValue on ProjectV2ItemFieldValue {
  ... on ProjectV2ItemFieldSingleSelectValue {
    name
    field { ... on ProjectV2FieldCommon { name } }
  }
}
"#
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default, Clone)]
    struct FakeTransport {
        responses: Arc<Mutex<VecDeque<Result<Value, TrackerError>>>>,
        calls: Arc<AtomicUsize>,
        queries: Arc<Mutex<Vec<String>>>,
        variables: Arc<Mutex<Vec<Value>>>,
    }

    impl FakeTransport {
        fn new(responses: Vec<Result<Value, TrackerError>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(responses))),
                calls: Arc::new(AtomicUsize::new(0)),
                queries: Arc::new(Mutex::new(Vec::new())),
                variables: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl GraphQLTransport for FakeTransport {
        async fn execute(&self, query: &str, variables: Value) -> Result<Value, TrackerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.queries.lock().unwrap().push(query.to_string());
            self.variables.lock().unwrap().push(variables);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("fake response available")
        }
    }

    fn config() -> TrackerConfig {
        TrackerConfig {
            kind: Some("github".to_string()),
            endpoint: "https://api.github.com/graphql".to_string(),
            token: "token".to_string(),
            owner: Some("acme".to_string()),
            project_number: Some(7),
            status_field: "Status".to_string(),
            priority_field: "Priority".to_string(),
            required_labels: Vec::new(),
            active_states: vec!["Todo".to_string()],
            terminal_states: vec!["Done".to_string()],
        }
    }

    fn field(name: &str, value: &str) -> Value {
        json!({ "name": value, "field": { "name": name } })
    }

    fn issue(id: &str, repo: &str, number: u64, title: &str) -> Value {
        json!({
            "__typename": "Issue",
            "id": id,
            "number": number,
            "title": title,
            "body": "Body",
            "url": format!("https://github.com/acme/{repo}/issues/{number}"),
            "state": "OPEN",
            "createdAt": "2026-06-01T00:00:00Z",
            "updatedAt": "2026-06-02T00:00:00Z",
            "repository": { "name": repo, "owner": { "login": "acme" } },
            "labels": { "nodes": [{ "name": " Bug " }, { "name": "BACKEND" }] },
            "blockedBy": { "nodes": [] }
        })
    }

    fn item(issue: Value, status: &str, priority: &str) -> Value {
        json!({
            "fieldValues": { "nodes": [field("Status", status), field("Priority", priority)] },
            "content": issue
        })
    }

    fn page(nodes: Vec<Value>, has_next: bool, cursor: Option<&str>) -> Value {
        json!({
            "data": {
                "organization": {
                    "projectV2": {
                        "items": {
                            "pageInfo": { "hasNextPage": has_next, "endCursor": cursor },
                            "nodes": nodes
                        }
                    }
                },
                "user": null
            }
        })
    }

    #[tokio::test]
    async fn pagination_preserves_order_across_pages() {
        let fake = FakeTransport::new(vec![
            Ok(page(
                vec![item(issue("I1", "web", 1, "First"), "Todo", "1 - Urgent")],
                true,
                Some("c1"),
            )),
            Ok(page(
                vec![item(issue("I2", "api", 2, "Second"), "Done", "P2")],
                false,
                None,
            )),
        ]);
        let tracker = GithubProjectsTracker::new(config(), fake.clone()).unwrap();

        let issues = tracker.fetch_candidate_issues().await.unwrap();

        assert_eq!(fake.calls(), 2);
        assert_eq!(
            issues.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec!["I1", "I2"]
        );
        assert_eq!(issues[0].priority, Some(1));
        assert_eq!(issues[1].priority, Some(2));
    }

    #[tokio::test]
    async fn normalization_lowercases_labels_priority_none_and_blockers() {
        let mut blocked = issue("I1", "web", 42, "Blocked");
        blocked["blockedBy"] = json!({
            "nodes": [{
                "__typename": "Issue",
                "id": "B1",
                "number": 7,
                "state": "CLOSED",
                "repository": { "name": "api", "owner": { "login": "acme" } },
                "projectItems": { "nodes": [{
                    "project": { "number": 7, "owner": { "login": "acme" } },
                    "fieldValues": { "nodes": [field("Status", "Done")] }
                }] }
            }]
        });
        let fake = FakeTransport::new(vec![Ok(page(
            vec![item(blocked, "In Progress", "High")],
            false,
            None,
        ))]);
        let tracker = GithubProjectsTracker::new(config(), fake).unwrap();

        let issues = tracker.fetch_candidate_issues().await.unwrap();
        let issue = &issues[0];

        assert_eq!(issue.identifier, "acme/web#42");
        assert_eq!(issue.labels, vec!["bug", "backend"]);
        assert_eq!(issue.priority, None);
        assert_eq!(issue.blocked_by.len(), 1);
        assert_eq!(issue.blocked_by[0].id.as_deref(), Some("B1"));
        assert_eq!(
            issue.blocked_by[0].identifier.as_deref(),
            Some("acme/api#7")
        );
        assert_eq!(issue.blocked_by[0].state.as_deref(), Some("Done"));
        assert!(issue.created_at.is_some());
        assert!(issue.updated_at.is_some());
    }

    #[tokio::test]
    async fn fetch_issues_by_empty_states_makes_no_api_call() {
        let fake = FakeTransport::new(vec![]);
        let tracker = GithubProjectsTracker::new(config(), fake.clone()).unwrap();

        let issues = tracker.fetch_issues_by_states(&[]).await.unwrap();

        assert!(issues.is_empty());
        assert_eq!(fake.calls(), 0);
    }

    #[tokio::test]
    async fn fetch_issues_by_states_filters_case_insensitively() {
        let fake = FakeTransport::new(vec![Ok(page(
            vec![
                item(issue("I1", "web", 1, "First"), "Todo", "1"),
                item(issue("I2", "web", 2, "Second"), "Done", "2"),
            ],
            false,
            None,
        ))]);
        let tracker = GithubProjectsTracker::new(config(), fake).unwrap();

        let issues = tracker
            .fetch_issues_by_states(&["todo".to_string()])
            .await
            .unwrap();

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, "I1");
    }

    #[tokio::test]
    async fn nodes_query_normalizes_issue_states_by_ids() {
        let mut node = issue("I9", "web", 9, "Ninth");
        node["projectItems"] = json!({
            "nodes": [{
                "project": { "number": 7, "owner": { "login": "acme" } },
                "fieldValues": { "nodes": [field("Status", "Review"), field("Priority", "P3")] }
            }]
        });
        let fake = FakeTransport::new(vec![Ok(json!({ "data": { "nodes": [node] } }))]);
        let tracker = GithubProjectsTracker::new(config(), fake.clone()).unwrap();

        let issues = tracker
            .fetch_issue_states_by_ids(&["I9".to_string()])
            .await
            .unwrap();

        assert_eq!(fake.calls(), 1);
        assert_eq!(issues[0].state, "Review");
        assert_eq!(issues[0].priority, Some(3));
        assert_eq!(issues[0].identifier, "acme/web#9");
    }

    #[tokio::test]
    async fn fetch_issue_states_by_empty_ids_makes_no_api_call() {
        let fake = FakeTransport::new(vec![]);
        let tracker = GithubProjectsTracker::new(config(), fake.clone()).unwrap();

        let issues = tracker.fetch_issue_states_by_ids(&[]).await.unwrap();

        assert!(issues.is_empty());
        assert_eq!(fake.calls(), 0);
    }

    #[tokio::test]
    async fn graphql_errors_map_to_tracker_error() {
        let fake = FakeTransport::new(vec![Ok(json!({ "errors": [{ "message": "bad" }] }))]);
        let tracker = GithubProjectsTracker::new(config(), fake).unwrap();

        let err = tracker.fetch_candidate_issues().await.unwrap_err();

        assert!(matches!(err, TrackerError::GraphqlErrors(_)));
    }

    #[tokio::test]
    async fn missing_end_cursor_errors_when_next_page_exists() {
        let fake = FakeTransport::new(vec![Ok(page(
            vec![item(issue("I1", "web", 1, "First"), "Todo", "1")],
            true,
            None,
        ))]);
        let tracker = GithubProjectsTracker::new(config(), fake).unwrap();

        let err = tracker.fetch_candidate_issues().await.unwrap_err();

        assert!(matches!(err, TrackerError::MissingEndCursor));
    }

    #[test]
    fn query_strings_contain_required_fragile_pieces() {
        let project_query = project_items_query();
        assert!(project_query.contains("organization(login: $owner)"));
        assert!(project_query.contains("user(login: $owner)"));
        assert!(project_query.contains("projectV2(number: $number)"));
        // Issue dependencies use GitHub's `Issue.blockedBy` connection (not the
        // non-existent `issueDependenciesBlockedBy`). Guard against regressions and
        // against declaring `$blockerPageSize` without using it.
        assert!(project_query.contains("blockedBy(first: $blockerPageSize)"));
        assert!(!project_query.contains("issueDependenciesBlockedBy"));

        let nodes_query = issue_nodes_query();
        assert!(nodes_query.contains("nodes(ids: $ids)"));
        assert!(nodes_query.contains("projectItems"));
        assert!(nodes_query.contains("blockedBy(first: $blockerPageSize)"));
        assert!(!nodes_query.contains("issueDependenciesBlockedBy"));
    }
}
