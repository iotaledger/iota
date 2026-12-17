// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! Checks of the Grafana dashboards. They read the JSON and scan the PromQL
//! text. They do not run PromQL.

use std::{collections::BTreeSet, fs, path::PathBuf};

use iota_traffic_controller::metrics::TrafficControllerMetrics;
use prometheus_filtered::Registry;

const RANGE_FUNCTIONS: [&str; 5] = ["rate", "irate", "increase", "delta", "deriv"];

const NOT_METRIC_NAMES: [&str; 22] = [
    "sum",
    "min",
    "max",
    "avg",
    "count",
    "group",
    "topk",
    "bottomk",
    "quantile",
    "stddev",
    "stdvar",
    "by",
    "without",
    "on",
    "ignoring",
    "group_left",
    "group_right",
    "bool",
    "and",
    "or",
    "unless",
    "offset",
];

fn dashboards_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dev-tools/grafana-local/dashboards")
}

fn collect_expressions(value: &serde_json::Value, expressions: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                match (key.as_str(), child) {
                    ("expr", serde_json::Value::String(expression)) => {
                        expressions.push(expression.clone());
                    }
                    _ => collect_expressions(child, expressions),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_expressions(item, expressions);
            }
        }
        _ => {}
    }
}

/// Every `expr` of a dashboard file, as `(file name, expression)`.
fn expressions_of_dashboards(only_file: Option<&str>) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut paths: Vec<_> = fs::read_dir(dashboards_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    for path in paths {
        let file_name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if only_file.is_some_and(|only| only != file_name) {
            continue;
        }
        let dashboard: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let mut expressions = Vec::new();
        collect_expressions(&dashboard, &mut expressions);
        found.extend(
            expressions
                .into_iter()
                .map(|expression| (file_name.clone(), expression)),
        );
    }
    found
}

fn is_identifier_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b':'
}

/// The text inside the parentheses that open at `open`, which is the index of
/// a `(`.
fn balanced_argument(text: &str, open: usize) -> &str {
    let mut depth = 0;
    for (offset, byte) in text.bytes().enumerate().skip(open) {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &text[open + 1..offset];
                }
            }
            _ => {}
        }
    }
    &text[open + 1..]
}

/// The range functions of `expression` whose argument selects series by
/// `__name__`. `rate` drops the metric name, so such a call returns series
/// with equal labels and Prometheus refuses the query.
fn range_functions_selecting_by_name(expression: &str) -> Vec<String> {
    let bytes = expression.as_bytes();
    let mut found = Vec::new();
    for function in RANGE_FUNCTIONS {
        for (start, _) in expression.match_indices(function) {
            let end = start + function.len();
            let before_ok = start == 0 || !is_identifier_char(bytes[start - 1]);
            let after = expression[end..].trim_start();
            if before_ok && after.starts_with('(') {
                let open = end + (expression[end..].len() - after.len());
                let argument = balanced_argument(expression, open);
                if argument.contains("__name__") {
                    found.push(format!("{function}({argument})"));
                }
            }
        }
    }
    found
}

/// Removes the text between the brackets of `{}`, `[]` and `""`, and the
/// label lists of `by`, `without`, `on`, `ignoring`, `group_left` and
/// `group_right`.
fn without_labels_and_ranges(expression: &str) -> String {
    let mut stripped = String::new();
    let mut closing = None;
    for character in expression.chars() {
        if let Some(close) = closing {
            if character == close {
                closing = None;
            }
            continue;
        }
        match character {
            '{' => closing = Some('}'),
            '[' => closing = Some(']'),
            '"' => closing = Some('"'),
            _ => stripped.push(character),
        }
    }
    for clause in [
        "by",
        "without",
        "on",
        "ignoring",
        "group_left",
        "group_right",
    ] {
        let mut result = String::new();
        let mut rest = stripped.as_str();
        while let Some(position) = rest.find(clause) {
            let end = position + clause.len();
            let boundary_before =
                position == 0 || !is_identifier_char(rest.as_bytes()[position - 1]);
            let after = rest[end..].trim_start();
            if boundary_before && after.starts_with('(') {
                let close = after.find(')').unwrap_or(after.len() - 1);
                result.push_str(&rest[..position]);
                rest = &after[close + 1..];
            } else {
                result.push_str(&rest[..end]);
                rest = &rest[end..];
            }
        }
        result.push_str(rest);
        stripped = result;
    }
    stripped
}

/// The metric names that `expression` selects: the identifiers that are not
/// functions, keywords, labels, label matchers or ranges.
fn metric_names_of(expression: &str) -> BTreeSet<String> {
    let stripped = without_labels_and_ranges(expression);
    let bytes = stripped.as_bytes();
    let mut names = BTreeSet::new();
    let mut index = 0;
    while index < bytes.len() {
        if !(bytes[index].is_ascii_alphabetic() || bytes[index] == b'_') {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_identifier_char(bytes[index]) {
            index += 1;
        }
        let word = &stripped[start..index];
        if stripped[index..].trim_start().starts_with('(') || NOT_METRIC_NAMES.contains(&word) {
            continue;
        }
        names.insert(word.to_owned());
    }
    names
}

fn registered_metric_names() -> BTreeSet<String> {
    let registry = Registry::new();
    let metrics = TrafficControllerMetrics::new(&registry);
    // A counter with labels has no series, and so no family in the registry,
    // until one series exists.
    metrics.tally_error_types.with_label_values(&["x"]).inc();
    registry
        .gather()
        .iter()
        .map(|family| family.name().to_owned())
        .collect()
}

#[test]
fn the_checker_finds_a_range_function_that_selects_by_metric_name() {
    let refused =
        r#"sum by (host) (rate({__name__=~"a_(b|c)_total",host=~"$host"}[$__rate_interval]))"#;
    assert_eq!(
        range_functions_selecting_by_name(refused),
        [r#"rate({__name__=~"a_(b|c)_total",host=~"$host"}[$__rate_interval])"#]
    );
    let accepted = r#"sum by (host) (rate(a_b_total{host=~"$host"}[$__rate_interval])) + sum by (host) (rate(a_c_total{host=~"$host"}[$__rate_interval]))"#;
    assert!(range_functions_selecting_by_name(accepted).is_empty());
    assert_eq!(
        range_functions_selecting_by_name(r#"increase ({__name__="a"}[5m])"#).len(),
        1
    );
}

#[test]
fn the_checker_reads_the_metric_names_of_an_expression() {
    assert_eq!(
        metric_names_of(
            r#"sum(rate(traffic_control_tally_error_types{host=~"$host"}[$__rate_interval])) by (error_type)"#
        ),
        BTreeSet::from(["traffic_control_tally_error_types".to_owned()])
    );
    assert_eq!(
        metric_names_of(
            r#"sum by (host, error_type) (rate(a{host=~"$host"}[1m])) + b{host=~"$host"} / on (host) c"#
        ),
        BTreeSet::from(["a".to_owned(), "b".to_owned(), "c".to_owned()])
    );
}

#[test]
fn no_dashboard_calls_a_range_function_on_series_selected_by_metric_name() {
    let mut offenders = Vec::new();
    for (file, expression) in expressions_of_dashboards(None) {
        for call in range_functions_selecting_by_name(&expression) {
            offenders.push(format!("{file}: {call}"));
        }
    }
    assert!(offenders.is_empty(), "{offenders:#?}");
}

#[test]
fn the_traffic_controller_dashboard_uses_only_registered_metrics() {
    let registered = registered_metric_names();
    let expressions = expressions_of_dashboards(Some("traffic-controller-dashboard.json"));
    assert!(!expressions.is_empty());
    let mut unknown = Vec::new();
    for (_, expression) in expressions {
        for name in metric_names_of(&expression) {
            if !registered.contains(&name) {
                unknown.push(format!("{name} in {expression}"));
            }
        }
    }
    assert!(unknown.is_empty(), "{unknown:#?}");
}
