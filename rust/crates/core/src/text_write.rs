use serde_json::{Map, Value};

use crate::CoreError;

/// Materialize an explicit final-newline request on literal text before an
/// effect is fingerprinted. Calling this again on canonical arguments is a
/// no-op. No bytes are removed or replaced.
pub fn prepare_text_final_newline(input: &mut Map<String, Value>) -> Result<(), CoreError> {
    let Some(ending) = input.get("final_newline") else {
        return Ok(());
    };
    let wanted = match ending.as_str() {
        Some("lf") => "\n",
        Some("crlf") => "\r\n",
        Some("none") => "",
        _ => {
            return Err(CoreError::new(
                "invalid_arguments",
                "final_newline must be lf, crlf or none",
            ));
        }
    };
    let Some(Value::String(content)) = input.get_mut("content") else {
        return Err(CoreError::new(
            "invalid_arguments",
            "final_newline requires literal string content",
        ));
    };
    let present = if content.ends_with("\r\n") {
        "\r\n"
    } else if content.ends_with('\n') {
        "\n"
    } else if content.ends_with('\r') {
        "\r"
    } else {
        ""
    };
    if present != wanted {
        if !present.is_empty() {
            return Err(CoreError::new(
                "invalid_arguments",
                "content has a conflicting final newline; send the intended bytes and matching final_newline",
            ));
        }
        content.push_str(wanted);
    }
    input.remove("final_newline");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn appends_only_an_explicit_missing_ending_and_preserves_every_other_byte() {
        for (text, ending, expected) in [
            ("žltý & 雨 ", Some("lf"), "žltý & 雨 \n"),
            ("text", Some("crlf"), "text\r\n"),
            ("text\r\n\r\n", Some("crlf"), "text\r\n\r\n"),
            ("text\n\n", Some("lf"), "text\n\n"),
            ("text ", Some("none"), "text "),
            ("text\r", None, "text\r"),
            ("text", None, "text"),
        ] {
            let mut input = json!({"content": text});
            if let Some(ending) = ending {
                input["final_newline"] = json!(ending);
            }
            prepare_text_final_newline(input.as_object_mut().unwrap()).unwrap();
            assert_eq!(input, json!({"content": expected}));
            prepare_text_final_newline(input.as_object_mut().unwrap()).unwrap();
            assert_eq!(input, json!({"content": expected}));
        }
    }

    #[test]
    fn refuses_conflicting_or_invalid_endings_without_mutating_the_input() {
        for (text, ending) in [
            ("text\r\n", json!("lf")),
            ("text\n", json!("crlf")),
            ("text\r", json!("none")),
            ("text\n", json!("none")),
            ("text", json!("auto")),
            ("text", json!(null)),
        ] {
            let original = json!({"content": text, "final_newline": ending});
            let mut input = original.clone();
            let err = prepare_text_final_newline(input.as_object_mut().unwrap()).unwrap_err();
            assert_eq!(err.code, "invalid_arguments");
            assert_eq!(input, original);
        }
    }
}
