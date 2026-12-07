//! Offline tool-selection benchmark (ADR-0045 P2 / T2.4).
//!
//! The suite is a self-contained JSON document (tools + query/expected pairs)
//! so the benchmark needs no provider key and no database. It measures the
//! catalog's retrieval quality and latency, which is the part tool_search
//! controls; end-to-end model accuracy still needs a live provider run.

use std::time::Instant;

use serde::Deserialize;

use crate::providers::ToolDef;
use crate::tools::catalog::ToolCatalog;
use crate::tools::{ToolAnnotations, ToolDescriptor};

#[derive(Debug, Clone, Deserialize)]
pub struct BenchTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_schema")]
    pub parameters: serde_json::Value,
}

fn default_schema() -> serde_json::Value {
    serde_json::json!({ "type": "object" })
}

#[derive(Debug, Clone, Deserialize)]
pub struct BenchCase {
    pub query: String,
    pub expected: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BenchSuite {
    /// Results to consider a hit (default 5).
    #[serde(default)]
    pub k: Option<usize>,
    pub tools: Vec<BenchTool>,
    pub cases: Vec<BenchCase>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BenchReport {
    pub tool_count: usize,
    pub case_count: usize,
    pub k: usize,
    pub accuracy_at_1: f64,
    pub accuracy_at_k: f64,
    pub mean_ms: f64,
    pub p95_ms: f64,
    /// Cases whose expected tool is not in the suite's tool list.
    pub missing_expected: Vec<String>,
}

/// Runs the suite against the keyword catalog.
pub fn run_suite(suite: &BenchSuite) -> BenchReport {
    let k = suite.k.unwrap_or(5).clamp(1, 100);
    let descriptors: Vec<ToolDescriptor> = suite
        .tools
        .iter()
        .map(|tool| {
            ToolDescriptor::from_def(
                ToolDef::new(&tool.name, &tool.description, tool.parameters.clone()),
                Some(ToolAnnotations::declared(true, false, true, false)),
            )
        })
        .collect();
    let catalog = ToolCatalog::from_descriptors(descriptors);
    let mut top1 = 0usize;
    let mut topk = 0usize;
    let mut timings = Vec::with_capacity(suite.cases.len());
    for case in &suite.cases {
        let started = Instant::now();
        let hits = catalog.search(&case.query, k);
        timings.push(started.elapsed().as_secs_f64() * 1_000.0);
        if hits.first().is_some_and(|hit| hit.name == case.expected) {
            top1 += 1;
        }
        if hits.iter().any(|hit| hit.name == case.expected) {
            topk += 1;
        }
    }
    let cases = suite.cases.len();
    let pct = |hits: usize| {
        if cases == 0 {
            0.0
        } else {
            hits as f64 / cases as f64 * 100.0
        }
    };
    timings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mean_ms = if timings.is_empty() {
        0.0
    } else {
        timings.iter().sum::<f64>() / timings.len() as f64
    };
    let p95_ms = if timings.is_empty() {
        0.0
    } else {
        let index = ((timings.len() as f64 - 1.0) * 0.95).round() as usize;
        timings[index.min(timings.len() - 1)]
    };
    let known: std::collections::HashSet<&str> =
        suite.tools.iter().map(|tool| tool.name.as_str()).collect();
    let missing_expected = suite
        .cases
        .iter()
        .filter(|case| !known.contains(case.expected.as_str()))
        .map(|case| case.expected.clone())
        .collect();
    BenchReport {
        tool_count: suite.tools.len(),
        case_count: cases,
        k,
        accuracy_at_1: pct(top1),
        accuracy_at_k: pct(topk),
        mean_ms,
        p95_ms,
        missing_expected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite() -> BenchSuite {
        BenchSuite {
            k: Some(3),
            tools: vec![
                BenchTool {
                    name: "read_file".into(),
                    description: "Read a text file".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
                BenchTool {
                    name: "send_email".into(),
                    description: "Send an email message".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
                BenchTool {
                    name: "grep".into(),
                    description: "Search file contents".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            ],
            cases: vec![
                BenchCase {
                    query: "read file".into(),
                    expected: "read_file".into(),
                },
                BenchCase {
                    query: "email message".into(),
                    expected: "send_email".into(),
                },
            ],
        }
    }

    #[test]
    fn reports_perfect_accuracy_for_clear_queries() {
        let report = run_suite(&suite());
        assert_eq!(report.tool_count, 3);
        assert_eq!(report.case_count, 2);
        assert_eq!(report.accuracy_at_1, 100.0);
        assert_eq!(report.accuracy_at_k, 100.0);
        assert!(report.missing_expected.is_empty());
    }

    #[test]
    fn flags_expected_tools_missing_from_the_suite() {
        let mut suite = suite();
        suite.cases.push(BenchCase {
            query: "delete".into(),
            expected: "delete_file".into(),
        });
        let report = run_suite(&suite);
        assert_eq!(report.missing_expected, vec!["delete_file".to_string()]);
        assert!(report.accuracy_at_k < 100.0);
    }

    #[test]
    fn caps_k_and_handles_empty_suites() {
        let mut suite = suite();
        suite.k = Some(0);
        assert_eq!(run_suite(&suite).k, 1);
        let empty = BenchSuite {
            k: None,
            tools: Vec::new(),
            cases: Vec::new(),
        };
        let report = run_suite(&empty);
        assert_eq!(report.k, 5);
        assert_eq!(report.accuracy_at_1, 0.0);
    }
}
