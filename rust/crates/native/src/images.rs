//! Image attachments on a native turn (ADR 0048).
//!
//! The frozen [`crate::TurnInput`] carries only [`ImageInput`] references:
//! the bytes never enter the durable task payload. The host resolves them
//! at attempt time through the consumer's [`NativeImageResolver`], checks
//! them against the frozen digest, and hands the verified bytes to the
//! driver, which owns the vendor encoding.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::capability::CapabilityState;
use crate::error::NativeRefusal;
use crate::ports::TurnInput;
use crate::target::NativeExecutionTarget;

/// Most images one admitted turn may carry.
pub const MAX_TURN_IMAGES: usize = 8;
/// Largest decoded image, in bytes.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Media types a native turn accepts.
pub const ALLOWED_IMAGE_MEDIA_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// A frozen reference to one image attachment. No bytes, no base64.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageInput {
    /// Host-owned identifier the resolver understands (e.g. a file id).
    pub reference: String,
    /// One of [`ALLOWED_IMAGE_MEDIA_TYPES`].
    pub media_type: String,
    /// Lowercase hex SHA-256 of the image bytes. Every attempt resends
    /// exactly these bytes or refuses (`image_identity_mismatch`).
    pub content_identity: String,
}

/// Image bytes resolved for one attempt. Never persisted.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for ResolvedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedImage")
            .field("media_type", &self.media_type)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Host port: fetch the bytes behind an [`ImageInput`] at attempt time.
/// The executor verifies media type, size and digest after the call.
#[async_trait]
pub trait NativeImageResolver: Send + Sync + std::fmt::Debug {
    async fn resolve(
        &self,
        image: &ImageInput,
        cancel: &CancellationToken,
    ) -> Result<ResolvedImage, NativeRefusal>;
}

/// Static checks on a turn's image references against its frozen target,
/// run at admission and again before any probe or spawn. Text-only input
/// always passes.
pub fn validate_turn_images(
    target: &NativeExecutionTarget,
    input: &TurnInput,
) -> Result<(), NativeRefusal> {
    if input.images.is_empty() {
        return Ok(());
    }
    if !target.content.images {
        return Err(NativeRefusal::new(
            "image_input_not_enabled",
            "the frozen content policy does not enable image input",
            false,
        ));
    }
    match target.capabilities.state("image-input") {
        CapabilityState::Supported { .. } | CapabilityState::Capable { .. } => {}
        CapabilityState::Unsupported { reason } => {
            return Err(NativeRefusal::new(
                "capability_unsupported",
                format!("image-input unsupported: {reason}"),
                false,
            ));
        }
        CapabilityState::Unknown => {
            return Err(NativeRefusal::new(
                "capability_unknown",
                format!(
                    "image-input is not known for backend version {:?}",
                    target.backend_version
                ),
                true,
            ));
        }
    }
    if input.images.len() > MAX_TURN_IMAGES {
        return Err(NativeRefusal::new(
            "image_count_exceeded",
            format!(
                "{} images exceed the limit of {MAX_TURN_IMAGES}",
                input.images.len()
            ),
            false,
        ));
    }
    for (index, image) in input.images.iter().enumerate() {
        if image.reference.trim().is_empty() {
            return Err(NativeRefusal::new(
                "image_reference_missing",
                format!("image {index} has an empty reference"),
                false,
            ));
        }
        if !ALLOWED_IMAGE_MEDIA_TYPES.contains(&image.media_type.as_str()) {
            return Err(NativeRefusal::new(
                "image_media_type_unsupported",
                format!("image {index} has media type '{}'", image.media_type),
                false,
            ));
        }
        if !is_sha256_hex(&image.content_identity) {
            return Err(NativeRefusal::new(
                "image_identity_invalid",
                format!("image {index} content identity is not a lowercase hex sha256"),
                false,
            ));
        }
    }
    Ok(())
}

/// Check resolved bytes against their frozen reference: same media type,
/// non-empty, within [`MAX_IMAGE_BYTES`], and the SHA-256 the reference
/// froze.
pub fn verify_resolved_image(
    image: &ImageInput,
    resolved: &ResolvedImage,
) -> Result<(), NativeRefusal> {
    if resolved.media_type != image.media_type {
        return Err(NativeRefusal::new(
            "image_media_type_mismatch",
            format!(
                "image '{}' resolved as '{}', frozen as '{}'",
                image.reference, resolved.media_type, image.media_type
            ),
            false,
        ));
    }
    if resolved.bytes.is_empty() {
        return Err(NativeRefusal::new(
            "image_empty",
            format!("image '{}' resolved to no bytes", image.reference),
            false,
        ));
    }
    if resolved.bytes.len() > MAX_IMAGE_BYTES {
        return Err(NativeRefusal::new(
            "image_too_large",
            format!(
                "image '{}' has {} bytes, the limit is {MAX_IMAGE_BYTES}",
                image.reference,
                resolved.bytes.len()
            ),
            false,
        ));
    }
    if sha256_hex(&resolved.bytes) != image.content_identity {
        return Err(NativeRefusal::new(
            "image_identity_mismatch",
            format!(
                "image '{}' bytes do not match the frozen content identity",
                image.reference
            ),
            false,
        ));
    }
    Ok(())
}

/// Length of the standard padded base64 encoding of `len` bytes.
#[must_use]
pub fn base64_encoded_len(len: usize) -> usize {
    len.div_ceil(3) * 4
}

/// Lowercase hex SHA-256, the form [`ImageInput::content_identity`] takes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilitySnapshot;
    use crate::ports::TurnResume;
    use crate::target::{
        AuthExpectation, ContentPolicy, EXECUTION_TARGET_SCHEMA_VERSION, NativeProfile,
    };
    use std::collections::BTreeMap;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake";

    fn target(images_enabled: bool, flag: Option<CapabilityState>) -> NativeExecutionTarget {
        let mut flags = BTreeMap::new();
        if let Some(state) = flag {
            flags.insert("image-input".to_owned(), state);
        }
        NativeExecutionTarget {
            schema_version: EXECUTION_TARGET_SCHEMA_VERSION,
            backend: "claude-code".into(),
            backend_version: Some("2.1.336".into()),
            profile: NativeProfile::PlainChat,
            executable: "/bin/claude".into(),
            requested_model: None,
            requested_effort: None,
            auth_expectation: AuthExpectation::SubscriptionLogin,
            capabilities: CapabilitySnapshot {
                backend: "claude-code".into(),
                matrix_version: 1,
                qualified_version: "2.1.336".into(),
                flags,
            },
            config_identity: "cfg".into(),
            system_prompt_revision: None,
            content: ContentPolicy {
                images: images_enabled,
                ..ContentPolicy::default()
            },
            feature_class: None,
            coding: None,
            advisor_model: None,
            reasoning_summaries: false,
        }
    }

    fn capable() -> Option<CapabilityState> {
        Some(CapabilityState::Capable {
            reason: "floor met".into(),
        })
    }

    fn image(bytes: &[u8]) -> ImageInput {
        ImageInput {
            reference: "file-1".into(),
            media_type: "image/png".into(),
            content_identity: sha256_hex(bytes),
        }
    }

    fn input(images: Vec<ImageInput>) -> TurnInput {
        TurnInput {
            input_id: "in-1".into(),
            text: "what is this?".into(),
            context_blocks: vec![],
            resume: TurnResume::Fresh {
                seed_history: vec![],
            },
            system_prompt_revision: None,
            system_prompt: None,
            max_vendor_turns: None,
            turn_deadline_ms: 60_000,
            json_schema: None,
            images,
        }
    }

    fn code(result: Result<(), NativeRefusal>) -> (String, bool) {
        let refusal = result.expect_err("must refuse");
        (refusal.code, refusal.retryable)
    }

    #[test]
    fn text_only_input_passes_without_image_policy() {
        assert_eq!(
            validate_turn_images(&target(false, None), &input(vec![])),
            Ok(())
        );
    }

    #[test]
    fn images_need_policy_and_capability() {
        let with = input(vec![image(PNG)]);
        assert_eq!(
            validate_turn_images(&target(true, capable()), &with),
            Ok(())
        );
        assert_eq!(
            code(validate_turn_images(&target(false, capable()), &with)),
            ("image_input_not_enabled".to_owned(), false)
        );
        let unsupported = Some(CapabilityState::Unsupported {
            reason: "outside this delivery".into(),
        });
        assert_eq!(
            code(validate_turn_images(&target(true, unsupported), &with)),
            ("capability_unsupported".to_owned(), false)
        );
        assert_eq!(
            code(validate_turn_images(&target(true, None), &with)),
            ("capability_unknown".to_owned(), true)
        );
    }

    #[test]
    fn count_media_type_reference_and_identity_limits() {
        let t = target(true, capable());
        let many = input(vec![image(PNG); MAX_TURN_IMAGES + 1]);
        assert_eq!(
            code(validate_turn_images(&t, &many)).0,
            "image_count_exceeded"
        );
        assert_eq!(
            validate_turn_images(&t, &input(vec![image(PNG); MAX_TURN_IMAGES])),
            Ok(())
        );
        for media_type in ALLOWED_IMAGE_MEDIA_TYPES {
            let mut ok = image(PNG);
            ok.media_type = media_type.to_owned();
            assert_eq!(validate_turn_images(&t, &input(vec![ok])), Ok(()));
        }
        let mut svg = image(PNG);
        svg.media_type = "image/svg+xml".into();
        assert_eq!(
            code(validate_turn_images(&t, &input(vec![svg]))).0,
            "image_media_type_unsupported"
        );
        let mut blank = image(PNG);
        blank.reference = " ".into();
        assert_eq!(
            code(validate_turn_images(&t, &input(vec![blank]))).0,
            "image_reference_missing"
        );
        let mut upper = image(PNG);
        upper.content_identity = upper.content_identity.to_uppercase();
        assert_eq!(
            code(validate_turn_images(&t, &input(vec![upper]))).0,
            "image_identity_invalid"
        );
    }

    #[test]
    fn resolved_bytes_must_match_the_frozen_reference() {
        let frozen = image(PNG);
        let good = ResolvedImage {
            media_type: "image/png".into(),
            bytes: PNG.to_vec(),
        };
        assert_eq!(verify_resolved_image(&frozen, &good), Ok(()));

        let changed = ResolvedImage {
            bytes: b"other bytes".to_vec(),
            ..good.clone()
        };
        assert_eq!(
            code(verify_resolved_image(&frozen, &changed)),
            ("image_identity_mismatch".to_owned(), false)
        );
        let relabelled = ResolvedImage {
            media_type: "image/jpeg".into(),
            ..good.clone()
        };
        assert_eq!(
            code(verify_resolved_image(&frozen, &relabelled)).0,
            "image_media_type_mismatch"
        );
        let empty = ResolvedImage {
            bytes: vec![],
            ..good.clone()
        };
        assert_eq!(
            code(verify_resolved_image(&image(b""), &empty)).0,
            "image_empty"
        );
        let huge = vec![0u8; MAX_IMAGE_BYTES + 1];
        let oversized = ResolvedImage {
            bytes: huge.clone(),
            ..good
        };
        assert_eq!(
            code(verify_resolved_image(&image(&huge), &oversized)).0,
            "image_too_large"
        );
    }

    #[test]
    fn admission_stanza_refuses_images_the_target_does_not_enable() {
        use crate::frozen::{
            EXECUTION_TARGET_PAYLOAD_KEY, TURN_INPUT_PAYLOAD_KEY, validate_frozen_stanza,
        };
        let stanza = |t: NativeExecutionTarget, i: TurnInput| {
            let mut map = serde_json::Map::new();
            map.insert(
                EXECUTION_TARGET_PAYLOAD_KEY.to_owned(),
                serde_json::to_value(crate::ExecutionTarget::Native(t)).unwrap(),
            );
            map.insert(
                TURN_INPUT_PAYLOAD_KEY.to_owned(),
                serde_json::to_value(i).unwrap(),
            );
            map
        };
        let with = input(vec![image(PNG)]);
        let err = validate_frozen_stanza(&stanza(target(false, capable()), with.clone()))
            .expect_err("images without the content policy are refused at admission");
        assert!(err.contains("image_input_not_enabled"), "{err}");
        assert_eq!(
            validate_frozen_stanza(&stanza(target(true, capable()), with)),
            Ok(())
        );
        assert_eq!(
            validate_frozen_stanza(&stanza(target(false, None), input(vec![]))),
            Ok(())
        );
    }

    #[test]
    fn resolved_image_debug_hides_bytes() {
        let resolved = ResolvedImage {
            media_type: "image/png".into(),
            bytes: PNG.to_vec(),
        };
        let shown = format!("{resolved:?}");
        assert!(shown.contains("len: 12") && !shown.contains("PNG"));
    }

    #[test]
    fn base64_length_is_padded() {
        assert_eq!(base64_encoded_len(0), 0);
        assert_eq!(base64_encoded_len(1), 4);
        assert_eq!(base64_encoded_len(3), 4);
        assert_eq!(base64_encoded_len(4), 8);
    }
}
