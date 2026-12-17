//! Quality-run metadata. Tool arguments and process output can contain user data.
use super::*;

pub(super) fn arguments(args: &Result<Vec<Value>, String>) -> Json {
    let Ok(args) = args else {
        return Json::Null;
    };
    Json::Array(
        args.iter()
            .map(|value| match value {
                Value::Unit => json!(["unit"]),
                Value::Bool(_) => json!(["bool"]),
                Value::I64(_) => json!(["i64"]),
                Value::U64(_) => json!(["u64"]),
                Value::Text(s) => json!(["text", s.len()]),
                Value::Bytes(b) => json!(["bytes", b.len()]),
                Value::Object(_) => json!(["object"]),
            })
            .collect(),
    )
}

pub(super) fn outcome(row: &mut Json, name: &str, success: bool, text: &str) {
    if !success {
        row["error_class"] = match text.strip_prefix("tool error: ") {
            Some("InvalidArguments") => "invalid_arguments",
            Some("UnknownInterface") => "unknown_interface",
            _ => "interface_failure",
        }
        .into();
        return;
    }
    if !model_harness::cli::SPECS
        .iter()
        .any(|spec| spec.name == name)
    {
        return;
    }
    let Ok(reply) = serde_json::from_str::<Json>(text) else {
        row["error_class"] = "invalid_tool_result".into();
        return;
    };
    let code = reply["exit_code"].as_i64();
    row["exit_code"] = json!(code);
    let state = reply["state"].as_str().unwrap_or("");
    if matches!(
        state,
        "running" | "completed" | "cancelled" | "missing" | "bound" | "failed"
    ) {
        row["state"] = state.into();
    }
    if let Some(truncated) = reply["truncated"].as_bool() {
        row["truncated"] = truncated.into();
    }
    let error = match state {
        "missing" => Some("missing_binding"),
        "cancelled" => Some("cancelled"),
        "failed" => Some("job_failed"),
        _ if code.is_some_and(|c| c != 0) => Some("process_exit"),
        _ => None,
    };
    if let Some(error) = error {
        row["error_class"] = error.into();
    }
}

/// Retain only numeric gateway coordinates and the kernel ticket. Arbitrary
/// model-supplied IDs, shell source and user paths stay out of the trace.
pub(super) fn native_coordinate(row: &mut Json, id: &str, text: &str) {
    let Some(rest) = id.strip_prefix("file_") else {
        return;
    };
    let mut parts = rest.split('_');
    let (Some(lane), Some(i), Some(j), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    if lane.len() != 32 || !lane.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let (Ok(i), Ok(j), Ok(job)) = (
        i.parse::<u32>(),
        j.parse::<u32>(),
        serde_json::from_str::<Json>(text),
    ) else {
        return;
    };
    if let Some(activity) = job["activity"].as_str()
        && activity
            .strip_prefix("native-job_")
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        row["native_coordinate"] = json!([i, j]);
        row["native_activity"] = activity.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_coordinates_retain_only_a_kernel_ticket_and_numeric_indices() {
        let mut row = json!({});
        let activity = format!("native-job_{}", "a".repeat(32));
        let text = json!({"activity":activity, "text":"private"}).to_string();
        native_coordinate(&mut row, "private", &text);
        assert_eq!(row, json!({}));
        let id = format!("file_{}_7_3", "b".repeat(32));
        native_coordinate(&mut row, &id, &json!({"activity":"private"}).to_string());
        assert_eq!(row, json!({}));
        native_coordinate(&mut row, &id, &text);
        assert_eq!(
            row,
            json!({"native_coordinate":[7,3],"native_activity":activity})
        );
    }

    #[test]
    fn diagnostic_retains_exit_and_argument_shape_without_their_contents() {
        let mut row = json!({"arguments": arguments(&Ok(vec![Value::Text("secret".into())]))});
        outcome(
            &mut row,
            "shell_run",
            true,
            r#"{"state":"completed","exit_code":127,"text":"secret","truncated":true}"#,
        );
        assert_eq!(
            row,
            json!({"arguments":[["text",6]],"state":"completed","exit_code":127,"truncated":true,"error_class":"process_exit"})
        );
        let mut err = json!({});
        outcome(&mut err, "file_read", false, "tool error: Failed(secret)");
        assert_eq!(err, json!({"error_class":"interface_failure"}));
    }
}
