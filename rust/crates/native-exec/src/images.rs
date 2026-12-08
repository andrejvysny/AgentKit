//! Image attachments for one attempt (ADR 0048): pre-spawn checks and
//! attempt-time resolution through the consumer's resolver.

use agentkit_native::{
    ImageInput, NativeBackend, NativeExecutionTarget, NativeImageResolver, NativeRefusal,
    ResolvedImage, TurnInput, base64_encoded_len, validate_turn_images, verify_resolved_image,
};
use tokio_util::sync::CancellationToken;

/// Static refusals that need no bytes: a turn with images but no resolver,
/// and the frozen-target checks admission already ran.
pub(crate) fn check_turn_images(
    resolver: Option<&dyn NativeImageResolver>,
    target: &NativeExecutionTarget,
    input: &TurnInput,
) -> Result<(), NativeRefusal> {
    if input.images.is_empty() {
        return Ok(());
    }
    if resolver.is_none() {
        return Err(NativeRefusal::new(
            "image_resolver_missing",
            "the turn carries images but the executor has no image resolver",
            false,
        ));
    }
    validate_turn_images(target, input)
}

/// The stdin frame of an image turn, resolved, verified and encoded before
/// any process exists; `None` for a text-only turn, which keeps encoding at
/// delivery. A frame over the stdin budget is refused here.
pub(crate) async fn encode_image_turn(
    backend: &dyn NativeBackend,
    resolver: Option<&dyn NativeImageResolver>,
    input: &TurnInput,
    max_stdin_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, NativeRefusal> {
    if input.images.is_empty() {
        return Ok(None);
    }
    let resolved = resolve_turn_images(resolver, &input.images, max_stdin_bytes, cancel).await?;
    let frame = backend.encode_input_with_images(input, &resolved)?;
    if frame.len() > max_stdin_bytes {
        return Err(over_budget(max_stdin_bytes));
    }
    Ok(Some(frame))
}

fn over_budget(max_stdin_bytes: usize) -> NativeRefusal {
    NativeRefusal::new(
        "image_stdin_budget_exceeded",
        format!("the image turn needs more than the {max_stdin_bytes}-byte stdin budget"),
        false,
    )
}

/// Resolve and verify every image, in order, stopping early once the
/// encoded images alone overflow the stdin budget.
async fn resolve_turn_images(
    resolver: Option<&dyn NativeImageResolver>,
    images: &[ImageInput],
    max_stdin_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Vec<ResolvedImage>, NativeRefusal> {
    let Some(resolver) = resolver else {
        return Err(NativeRefusal::new(
            "image_resolver_missing",
            "the turn carries images but the executor has no image resolver",
            false,
        ));
    };
    let mut resolved = Vec::with_capacity(images.len());
    let mut encoded_total = 0usize;
    for image in images {
        // A resolver that ignores the token must not hold a cancelled attempt.
        let bytes = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(NativeRefusal::new(
                    "cancelled",
                    "image resolution cancelled",
                    true,
                ));
            }
            result = resolver.resolve(image, cancel) => result?,
        };
        verify_resolved_image(image, &bytes)?;
        encoded_total = encoded_total.saturating_add(base64_encoded_len(bytes.bytes.len()));
        if encoded_total > max_stdin_bytes {
            return Err(over_budget(max_stdin_bytes));
        }
        resolved.push(bytes);
    }
    Ok(resolved)
}
