//! `sandbox_edit_file` (ADR 0050 §2): an exact string replacement, a write
//! like `sandbox_write_file` (ledger, mode table, network ask, not-started
//! shape before its row). The workspace service reads the file, matches
//! and writes back under the workspace lease, after its own replay check,
//! so a delivery of an id that already has its row reads it back and never
//! edits twice (INV-3). The write is a compare-and-swap on the digest read:
//! a file changed in between is `edit_stale` and nothing is written.

use agentkit_core::{ToolContext, ToolResult};
use agentkit_workspaces::EditRequest;
use serde_json::Value;

use crate::defs::ToolKind;
use crate::envelope::{Refusal, not_started};
use crate::mutate::{admit, approve_shown};
use crate::paths::{Roots, file_ref, guest_path};
use crate::render;
use crate::run_tool::{service_refusal, text_arg};
use crate::tool::Staged;

/// The request, or why the call is refused before anything ran.
fn edit_request(staged: &Staged, input: &Value) -> Result<EditRequest, Refusal> {
    let folder = staged.binding.binding.folder.as_ref();
    let file = file_ref(text_arg(input, "file_path")?, folder, Roots::Both)?;
    let old_string = text_arg(input, "old_string")?;
    let new_string = text_arg(input, "new_string")?;
    let replace_all = match &input["replace_all"] {
        Value::Null => false,
        Value::Bool(all) => *all,
        _ => {
            return Err(Refusal::new(
                "invalid_arguments",
                "replace_all must be true or false",
            ));
        }
    };
    if old_string.is_empty() {
        return Err(Refusal::new(
            "invalid_arguments",
            "old_string must not be empty; use sandbox_write_file to create a file",
        ));
    }
    if old_string == new_string {
        return Err(Refusal::new(
            "edit_no_change",
            "old_string and new_string are the same; nothing would change",
        ));
    }
    Ok(EditRequest {
        file,
        old_string: old_string.to_owned(),
        new_string: new_string.to_owned(),
        replace_all,
    })
}

/// `sandbox_edit_file`.
pub(crate) async fn edit(staged: &Staged, context: &ToolContext, input: &Value) -> ToolResult {
    let limits = &context.limits;
    let request = match edit_request(staged, input) {
        Ok(request) => request,
        Err(refusal) => return not_started(&refusal, limits),
    };
    let path = guest_path(staged.binding.binding.folder.as_ref(), &request.file);
    let admitted = match admit(staged, ToolKind::EditFile, context, input).await {
        Ok(admitted) => admitted,
        Err(refusal) => return not_started(&refusal, limits),
    };
    let warnings = approve_shown(staged, ToolKind::EditFile, context, &admitted).await;
    let op = match admitted.op_context(context) {
        Ok(op) => op,
        Err(refusal) => return not_started(&refusal, limits),
    };
    let service = &staged.shared.service;
    let mut result = match service
        .edit_file(&op, &admitted.binding.binding, request)
        .await
    {
        Ok(edited) => render::edit(&edited, &path, limits),
        Err(error) => service_refusal(error, limits),
    };
    result.warnings.extend(warnings);
    result
}
