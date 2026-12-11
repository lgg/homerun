use anyhow::Result;
use serde_yaml_ng::Value;
use std::collections::HashSet;

/// Match literal runner labels in actual job declarations. Dynamic expressions
/// are not evaluated because their runtime context is unavailable during discovery.
pub fn matching_runs_on_labels(content: &str, labels: &[String]) -> Result<Vec<String>> {
    let workflow: Value = serde_yaml_ng::from_str(content)?;
    let mut candidates = HashSet::new();
    if let Some(jobs) = workflow.get("jobs").and_then(Value::as_mapping) {
        for job in jobs.values() {
            if let Some(runs_on) = job.get("runs-on") {
                let labels = if runs_on.is_mapping() {
                    runs_on.get("labels")
                } else {
                    Some(runs_on)
                };
                if let Some(labels) = labels {
                    collect_labels(labels, &mut candidates);
                }
            }
        }
    }

    let mut seen = HashSet::new();
    Ok(labels
        .iter()
        .filter_map(|label| {
            let trimmed = label.trim();
            let normalized = trimmed.to_ascii_lowercase();
            (candidates.contains(&normalized) && seen.insert(normalized))
                .then(|| trimmed.to_string())
        })
        .collect())
}

fn collect_labels(value: &Value, candidates: &mut HashSet<String>) {
    if let Some(label) = value.as_str() {
        let label = label.trim();
        if !label.is_empty() && !label.contains("${{") {
            candidates.insert(label.to_ascii_lowercase());
        }
    } else if let Some(items) = value.as_sequence() {
        for item in items {
            if item.is_string() {
                collect_labels(item, candidates);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> Vec<String> {
        vec!["self-hosted".into(), "Linux".into(), "x64".into()]
    }

    #[test]
    fn matches_scalar_and_quoted_values() {
        assert_eq!(
            matching_runs_on_labels("jobs:\n  build:\n    runs-on: self-hosted\n", &labels())
                .unwrap(),
            vec!["self-hosted"]
        );
        assert_eq!(
            matching_runs_on_labels("jobs: {build: {runs-on: 'SELF-HOSTED'}}", &labels()).unwrap(),
            vec!["self-hosted"]
        );
    }

    #[test]
    fn matches_inline_and_block_sequences() {
        let inline = "jobs:\n  build:\n    runs-on: [self-hosted, Linux, x64]\n";
        let block = "jobs:\n  build:\n    runs-on:\n      - self-hosted\n      - 'Linux'\n      - x64 # architecture\n";
        for workflow in [inline, block] {
            assert_eq!(
                matching_runs_on_labels(workflow, &labels()).unwrap(),
                vec!["self-hosted", "Linux", "x64"]
            );
        }
    }

    #[test]
    fn matches_group_labels_but_not_group_names() {
        let workflow = "jobs: {build: {runs-on: {group: x64, labels: [self-hosted, Linux]}}}";
        assert_eq!(
            matching_runs_on_labels(workflow, &labels()).unwrap(),
            vec!["self-hosted", "Linux"]
        );
    }

    #[test]
    fn ignores_shell_text_comments_substrings_and_expressions() {
        let workflow = "jobs:\n  build:\n    runs-on: custom-self-hosted-pool\n    steps:\n      - run: |\n          runs-on: self-hosted\n  dynamic:\n    runs-on: ${{ matrix.runner }}\n";
        assert!(matching_runs_on_labels(workflow, &labels())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn invalid_yaml_is_an_error_not_an_empty_match() {
        assert!(matching_runs_on_labels("jobs: [", &labels()).is_err());
    }

    #[test]
    fn deduplicates_configured_labels_case_insensitively() {
        let configured = vec!["self-hosted".into(), "SELF-HOSTED".into()];
        assert_eq!(
            matching_runs_on_labels(
                "jobs: {build: {runs-on: [self-hosted, self-hosted]}}",
                &configured
            )
            .unwrap(),
            vec!["self-hosted"]
        );
    }
}
