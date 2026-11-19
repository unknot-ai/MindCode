use serde::{Deserialize, Serialize};

pub const MAX_QUESTION_OPTIONS: usize = 8;
pub const MAX_QUESTION_BYTES: usize = 64 * 1024;
pub const MAX_OPTION_LABEL_BYTES: usize = 256;
pub const MAX_OPTION_DESCRIPTION_BYTES: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

pub fn validate_question(question: &str, options: &[QuestionOption]) -> Result<(), &'static str> {
    if question.trim().is_empty() {
        return Err("ask_user requires a question");
    }
    validate_question_options(options)?;
    if format_question(question, options).len() > MAX_QUESTION_BYTES {
        return Err("ask_user question including options must be at most 64 KiB");
    }
    Ok(())
}

pub fn validate_question_options(options: &[QuestionOption]) -> Result<(), &'static str> {
    if options.len() > MAX_QUESTION_OPTIONS {
        return Err("ask_user accepts at most 8 options");
    }
    for option in options {
        if option.label.trim().is_empty() || option.label.len() > MAX_OPTION_LABEL_BYTES {
            return Err("ask_user option labels must be nonempty and at most 256 bytes");
        }
        if option.description.len() > MAX_OPTION_DESCRIPTION_BYTES {
            return Err("ask_user option descriptions must be at most 2048 bytes");
        }
    }
    Ok(())
}

/// The same question remains readable in model history and text-only clients.
pub fn format_question(question: &str, options: &[QuestionOption]) -> String {
    if options.is_empty() {
        return question.to_owned();
    }
    let mut text = question.to_owned();
    text.push('\n');
    for (index, option) in options.iter().enumerate() {
        text.push_str(&format!(
            "\n{}. {}",
            index + 1,
            option.label.trim().replace('\n', "\n   ")
        ));
        if !option.description.trim().is_empty() {
            text.push_str(" — ");
            text.push_str(&option.description.trim().replace('\n', "\n   "));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_limits_count_bytes_and_allow_an_omitted_description() {
        let mut option: QuestionOption = serde_json::from_str(r#"{"label":"当前组件"}"#).unwrap();
        assert!(option.description.is_empty());
        assert_eq!(validate_question_options(&[option.clone()]), Ok(()));
        assert!(validate_question_options(&vec![option.clone(); 9]).is_err());
        option.label = " ".into();
        assert!(validate_question_options(&[option.clone()]).is_err());
        option.label = "界".repeat(86);
        assert!(validate_question_options(&[option.clone()]).is_err());
        option.label = "a".repeat(256);
        option.description = "a".repeat(2048);
        assert_eq!(validate_question_options(&[option.clone()]), Ok(()));
        option.description.push('a');
        assert!(validate_question_options(&[option]).is_err());
    }

    #[test]
    fn text_clients_keep_multiline_choices_and_the_complete_question_fits() {
        let options = vec![QuestionOption {
            label: "Current file".into(),
            description: "Keep the change small\nReview it first".into(),
        }];
        assert_eq!(
            format_question("Which files?", &options),
            "Which files?\n\n1. Current file — Keep the change small\n   Review it first"
        );
        let mut question = "a".repeat(MAX_QUESTION_BYTES - format_question("", &options).len());
        assert_eq!(validate_question(&question, &options), Ok(()));
        question.push('a');
        assert!(validate_question(&question, &options).is_err());
        assert!(validate_question(" ", &[]).is_err());
    }

    #[test]
    fn legacy_decisions_keep_their_wire_shape() {
        let old = serde_json::json!({"kind": "ask_user", "question": "Which files?"});
        let decision: crate::Decision = serde_json::from_value(old.clone()).unwrap();
        assert!(
            matches!(&decision, crate::Decision::AskUser { options, .. } if options.is_empty())
        );
        assert_eq!(serde_json::to_value(decision).unwrap(), old);
    }
}
