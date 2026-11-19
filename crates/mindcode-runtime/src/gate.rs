use async_trait::async_trait;
use mindcode_core::{CompletionClaim, CompletionGate, Evidence, GateContext};
use std::collections::HashMap;

/// Accepts a claim when every required criterion cites valid evidence from
/// this Run. A task without criteria is accepted as claimed.
pub struct DefaultCompletionGate;

#[async_trait]
impl CompletionGate for DefaultCompletionGate {
    async fn validate(
        &self,
        ctx: GateContext<'_>,
        claim: &CompletionClaim,
    ) -> Result<(), Vec<String>> {
        let evidence: HashMap<&str, &Evidence> =
            ctx.evidence.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut reasons = Vec::new();
        for id in claim.criterion_evidence.keys() {
            if !ctx.criteria.iter().any(|c| &c.id == id) {
                reasons.push(format!("unknown acceptance criterion: {id}"));
            }
        }
        for criterion in ctx.criteria {
            let refs = claim
                .criterion_evidence
                .get(&criterion.id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if refs.is_empty() {
                if criterion.required {
                    reasons.push(format!(
                        "acceptance criterion lacks evidence: {}",
                        criterion.description
                    ));
                }
                continue;
            }
            for reference in refs {
                match evidence.get(reference.as_str()) {
                    None => reasons.push(format!(
                        "criterion {} cites unknown evidence {reference}",
                        criterion.id
                    )),
                    Some(e) if e.run_id != ctx.run_id => reasons.push(format!(
                        "criterion {} cites evidence of another run: {reference}",
                        criterion.id
                    )),
                    Some(e) if !e.valid => reasons.push(format!(
                        "criterion {} cites invalid evidence {reference}",
                        criterion.id
                    )),
                    Some(_) => {}
                }
            }
        }
        if reasons.is_empty() {
            Ok(())
        } else {
            Err(reasons)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::AcceptanceCriterion;

    fn evidence(id: &str, run_id: &str, valid: bool) -> Evidence {
        Evidence {
            id: id.into(),
            run_id: run_id.into(),
            batch_id: "b".into(),
            action_id: "a".into(),
            tool: "command".into(),
            valid,
        }
    }

    fn criterion(id: &str, required: bool) -> AcceptanceCriterion {
        AcceptanceCriterion {
            id: id.into(),
            description: format!("criterion {id}"),
            required,
        }
    }

    async fn check(
        criteria: &[AcceptanceCriterion],
        evidence: &[Evidence],
        refs: &[(&str, &[&str])],
    ) -> Result<(), Vec<String>> {
        let claim = CompletionClaim {
            summary: "done".into(),
            criterion_evidence: refs
                .iter()
                .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
                .collect(),
        };
        let ctx = GateContext {
            run_id: "r1",
            criteria,
            evidence,
        };
        DefaultCompletionGate.validate(ctx, &claim).await
    }

    #[tokio::test]
    async fn accepts_without_criteria_and_with_valid_evidence() {
        assert!(check(&[], &[], &[]).await.is_ok());
        let criteria = [criterion("c1", true), criterion("c2", false)];
        let evidence = [evidence("e1", "r1", true)];
        assert!(check(&criteria, &evidence, &[("c1", &["e1"])])
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn rejects_missing_unknown_foreign_and_invalid_evidence() {
        let criteria = [criterion("c1", true)];
        let evidence = [
            evidence("bad", "r1", false),
            evidence("foreign", "r0", true),
        ];
        assert!(check(&criteria, &evidence, &[]).await.is_err());
        assert!(check(&criteria, &evidence, &[("c1", &["nope"])])
            .await
            .is_err());
        assert!(check(&criteria, &evidence, &[("c1", &["bad"])])
            .await
            .is_err());
        assert!(check(&criteria, &evidence, &[("c1", &["foreign"])])
            .await
            .is_err());
        assert!(check(&[], &evidence, &[("ghost", &["bad"])]).await.is_err());
    }
}
