use serde::Serialize;
use uuid::Uuid;

/// A bounded diagnostic that can cross process boundaries and be persisted.
/// Callers supply normalized causes and messages rather than raw provider data.
#[derive(Debug, Serialize)]
pub struct OperationDiagnostic<'a> {
    pub error_code: &'a str,
    pub category: &'a str,
    pub correlation_id: Uuid,
    pub trace_id: Uuid,
    pub root_cause: Option<String>,
    pub retryable: bool,
    pub recovery: Recovery,
    pub user_message: &'a str,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    RetryWithBudget,
    Stop,
    Reconcile,
}
