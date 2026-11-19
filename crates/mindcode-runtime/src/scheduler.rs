use mindcode_core::{PreparedAction, Risk};
use std::collections::HashSet;

/// Splits a batch into groups that run one after another. Consecutive
/// read-only actions share a group and run concurrently unless they repeat a
/// concurrency key; every other action runs alone. Returns indices into
/// `actions`, covering each exactly once in the original order.
pub fn execution_groups(actions: &[&PreparedAction]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut keys: HashSet<&str> = HashSet::new();
    let mut open = false;
    for (index, prepared) in actions.iter().enumerate() {
        if prepared.risk != Risk::ReadOnly {
            groups.push(vec![index]);
            open = false;
            continue;
        }
        let key = prepared.action.concurrency_key.as_deref();
        if !open || key.is_some_and(|k| keys.contains(k)) {
            groups.push(Vec::new());
            keys.clear();
            open = true;
        }
        keys.extend(key);
        groups.last_mut().unwrap().push(index);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::ActionRequest;
    use serde_json::json;

    fn prepared(risk: Risk, key: Option<&str>) -> PreparedAction {
        PreparedAction {
            action: ActionRequest {
                id: "a".into(),
                name: "tool".into(),
                arguments: json!({}),
                concurrency_key: key.map(str::to_string),
            },
            risk,
            file_intent: None,
            requires_confirmation: false,
            timeout: Default::default(),
        }
    }

    fn groups(actions: &[PreparedAction]) -> Vec<Vec<usize>> {
        execution_groups(&actions.iter().collect::<Vec<_>>())
    }

    #[test]
    fn read_only_runs_together_and_writes_alone() {
        use Risk::*;
        let actions = [
            prepared(ReadOnly, None),
            prepared(ReadOnly, None),
            prepared(Write, None),
            prepared(Write, None),
            prepared(ReadOnly, None),
            prepared(Dangerous, None),
        ];
        assert_eq!(
            groups(&actions),
            vec![vec![0, 1], vec![2], vec![3], vec![4], vec![5]]
        );
        assert!(groups(&[]).is_empty());
    }

    #[test]
    fn repeated_concurrency_key_starts_a_new_group() {
        use Risk::ReadOnly;
        let actions = [
            prepared(ReadOnly, Some("s1")),
            prepared(ReadOnly, Some("s2")),
            prepared(ReadOnly, None),
            prepared(ReadOnly, Some("s1")),
            prepared(ReadOnly, Some("s2")),
        ];
        assert_eq!(groups(&actions), vec![vec![0, 1, 2], vec![3, 4]]);
    }
}
