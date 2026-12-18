//! Fixture-fed findings producer.
//!
//! Turns durable fleet finding records into decision-ready
//! [`docket_core::NewItem`]s: injected context, a stated recommendation and a
//! declarative [`docket_core::ActionDescriptor`], checked at this producer
//! boundary by [`docket_core::validate_item`] (design law 2).
//!
//! Design law 1: this crate maps and refuses only. It never executes,
//! dispatches, reads a live system, or writes the ledger; emitted items reach
//! the ledger through the existing `create_items` surface.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::str::FromStr;

use docket_core::{validate_item, ActionDescriptor, NewItem, ProducerError};
use serde::{Deserialize, Serialize};

/// One durable fleet finding record, exactly as the collector persists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingRecord {
    /// Stable finding identity assigned by the collector.
    pub finding_id: String,
    /// Agent that raised the finding.
    pub agent: String,
    /// Plane issue UUID the finding refers to.
    pub issue_id: String,
    /// Human-readable issue identifier (e.g. `DOCKET-3`).
    pub identifier: String,
    /// Canonical issue URL.
    pub issue_url: String,
    /// Scope revision the finding was observed at.
    pub revision: String,
    /// Decision category of the finding.
    pub category: Category,
    /// What was observed.
    pub observation: String,
    /// Why it matters.
    pub consequence: String,
    /// Evidence lines for the decider.
    pub evidence: Vec<String>,
    /// The action the finding asks for.
    pub requested_action: String,
    /// Party responsible for the follow-up.
    pub responsible_party: String,
}

/// Finding categories. An unrecognized category is a refusal, never a
/// silent default (design law 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Accepted work has an unmet acceptance criterion.
    AcceptanceGap,
    /// Doctrine or policy conflicts with observed behavior.
    DoctrineConflict,
    /// Context is stale relative to the live record.
    StaleContext,
    /// Ownership of a surface or artifact is unresolved.
    OwnershipGap,
}

impl Category {
    /// Stable snake_case wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AcceptanceGap => "acceptance_gap",
            Self::DoctrineConflict => "doctrine_conflict",
            Self::StaleContext => "stale_context",
            Self::OwnershipGap => "ownership_gap",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Category {
    type Err = UnknownCategory;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "acceptance_gap" => Ok(Self::AcceptanceGap),
            "doctrine_conflict" => Ok(Self::DoctrineConflict),
            "stale_context" => Ok(Self::StaleContext),
            "ownership_gap" => Ok(Self::OwnershipGap),
            _ => Err(UnknownCategory(raw.to_string())),
        }
    }
}

/// The raw category string is not one of the four decision categories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownCategory(pub String);

impl fmt::Display for UnknownCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown category {:?}", self.0)
    }
}

/// Why a finding record was refused instead of mapped to an item. Every
/// variant is reported to the caller; refused records never enter the item
/// stream or the cursor.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    /// The category is not a known decision category.
    #[error("producer bug: unknown category {0:?}")]
    UnknownCategory(String),
    /// The record does not have the documented finding shape.
    #[error("malformed finding record: {0}")]
    Malformed(String),
    /// `finding_id` or `identifier` is empty.
    #[error("producer bug: empty {0}")]
    EmptyIdentity(&'static str),
    /// The producer-boundary law in `docket_core` rejected the mapped item.
    #[error("{0}")]
    Producer(#[from] ProducerError),
}

/// Parse one raw JSON record, classifying an unknown category as a refusal
/// before serde can default it away.
///
/// # Errors
/// Returns [`Refusal::UnknownCategory`] for an unrecognized category and
/// [`Refusal::Malformed`] for any other shape violation.
pub fn parse_finding(value: serde_json::Value) -> Result<FindingRecord, Refusal> {
    if let Some(raw) = value.get("category") {
        let name = raw
            .as_str()
            .ok_or_else(|| Refusal::Malformed("category must be a string".to_string()))?;
        if Category::from_str(name).is_err() {
            return Err(Refusal::UnknownCategory(name.to_string()));
        }
    }
    serde_json::from_value(value).map_err(|error| Refusal::Malformed(error.to_string()))
}

/// Map one finding record to a validated [`NewItem`].
///
/// Deterministic and clock-free: every emitted field comes from the record
/// itself, so the same record always yields the same item.
///
/// # Errors
/// Returns [`Refusal`] when the record cannot form a decision-ready item:
/// empty `finding_id`/`identifier`, empty observation
/// ([`ProducerError::MissingContext`]), empty `requested_action`
/// ([`ProducerError::MissingRecommendation`]), or empty `responsible_party`
/// ([`ProducerError::EmptyActionDescriptor`]).
pub fn map_finding(record: &FindingRecord) -> Result<NewItem, Refusal> {
    if record.finding_id.trim().is_empty() {
        return Err(Refusal::EmptyIdentity("finding_id"));
    }
    if record.identifier.trim().is_empty() {
        return Err(Refusal::EmptyIdentity("identifier"));
    }
    if record.observation.trim().is_empty() {
        return Err(Refusal::Producer(ProducerError::MissingContext));
    }
    if record.requested_action.trim().is_empty() {
        return Err(Refusal::Producer(ProducerError::MissingRecommendation));
    }
    if record.responsible_party.trim().is_empty() {
        return Err(Refusal::Producer(ProducerError::EmptyActionDescriptor));
    }

    let context = render_context(record);
    let action = ActionDescriptor {
        target: record.responsible_party.clone(),
        operation: "review_finding".to_string(),
        params: serde_json::json!({
            "finding_id": record.finding_id,
            "issue_id": record.issue_id,
            "issue_url": record.issue_url,
            "revision": record.revision,
            "category": record.category.as_str(),
        }),
    };
    // Design law 2: every mapped item passes the core producer boundary
    // before it can be emitted.
    validate_item(&context, &record.requested_action, Some(&action))?;
    Ok(NewItem {
        source: "plane".to_string(),
        title: format!(
            "[{}] {}: decision needed",
            record.identifier,
            record.category.as_str()
        ),
        context,
        recommendation: record.requested_action.clone(),
        action_descriptor: action,
    })
}

/// Fixed markdown context block: everything the decider needs, in record
/// order, with no timestamps, host paths, or map ordering.
fn render_context(record: &FindingRecord) -> String {
    let mut context = String::new();
    context.push_str(&format!("# Finding {}\n\n", record.identifier));
    context.push_str(&format!("- finding_id: {}\n", record.finding_id));
    context.push_str(&format!("- agent: {}\n", record.agent));
    context.push_str(&format!("- identifier: {}\n", record.identifier));
    context.push_str(&format!("- issue_url: {}\n", record.issue_url));
    context.push_str(&format!("- revision: {}\n", record.revision));
    context.push_str(&format!("- category: {}\n", record.category.as_str()));
    context.push_str("\n## Observation\n\n");
    context.push_str(&record.observation);
    context.push_str("\n\n## Consequence\n\n");
    context.push_str(&record.consequence);
    context.push_str("\n\n## Evidence\n\n");
    for line in &record.evidence {
        context.push_str(&format!("- {line}\n"));
    }
    context
}

/// Durable idempotency cursor: `{"schema_version":1,"filed":{"<id>":"<rev>"}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// Cursor schema version written by this producer.
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Last filed revision per finding id.
    pub filed: BTreeMap<String, String>,
}

const fn default_schema_version() -> u32 {
    1
}

impl Default for Cursor {
    fn default() -> Self {
        Self::new()
    }
}

impl Cursor {
    /// Empty cursor.
    #[must_use]
    pub fn new() -> Self {
        Self {
            schema_version: default_schema_version(),
            filed: BTreeMap::new(),
        }
    }

    /// Load the cursor file; a missing file loads as an empty cursor.
    ///
    /// # Errors
    /// Returns an error when the file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::new()),
            Err(error) => Err(error),
        }
    }

    /// True when this `(finding_id, revision)` pair has not been filed yet.
    #[must_use]
    pub fn needs_filing(&self, finding_id: &str, revision: &str) -> bool {
        self.filed
            .get(finding_id)
            .is_none_or(|seen| seen != revision)
    }

    /// Remember an emitted pair in memory.
    pub fn record(&mut self, finding_id: &str, revision: &str) {
        self.filed
            .insert(finding_id.to_string(), revision.to_string());
    }

    /// Persist atomically: write a same-directory temporary file, then
    /// rename it over the cursor path so readers never see a partial file.
    ///
    /// # Errors
    /// Returns an error when the temporary file cannot be written or the
    /// rename fails; the cursor path is left untouched on failure.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let file_name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "cursor path has no file name")
        })?;
        let mut temporary_name = file_name.to_os_string();
        temporary_name.push(".tmp");
        let temporary = path.with_file_name(temporary_name);
        let body = serde_json::to_vec_pretty(self)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::write(&temporary, body)?;
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(())
    }
}

/// Result of mapping one findings batch against a cursor.
#[derive(Debug, Default)]
pub struct BatchReport {
    /// Items that must be emitted (new or changed revision), in input order.
    pub items: Vec<NewItem>,
    /// Refusals in input order, with the zero-based input index.
    pub refusals: Vec<(usize, Refusal)>,
    /// Records already filed at the same revision.
    pub skipped: usize,
}

/// Map every raw record against the cursor, updating it in memory for
/// emitted items only. Refused records never advance the cursor.
#[must_use]
pub fn process(records: &[serde_json::Value], cursor: &mut Cursor) -> BatchReport {
    let mut report = BatchReport::default();
    for (index, value) in records.iter().enumerate() {
        let record = match parse_finding(value.clone()) {
            Ok(record) => record,
            Err(refusal) => {
                report.refusals.push((index, refusal));
                continue;
            }
        };
        let item = match map_finding(&record) {
            Ok(item) => item,
            Err(refusal) => {
                report.refusals.push((index, refusal));
                continue;
            }
        };
        if !cursor.needs_filing(&record.finding_id, &record.revision) {
            report.skipped += 1;
            continue;
        }
        cursor.record(&record.finding_id, &record.revision);
        report.items.push(item);
    }
    report
}
