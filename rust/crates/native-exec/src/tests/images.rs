use super::*;
use agentkit_native::{ImageInput, NativeImageResolver, ResolvedImage, sha256_hex};

// ----- image attachments (ADR 0048) -------------------------------------

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimage-bytes";

#[derive(Debug, Default)]
struct FakeResolver {
    /// Bytes served for every reference; `None` serves `PNG`.
    bytes: Option<Vec<u8>>,
    refusal: Option<NativeRefusal>,
    calls: AtomicUsize,
}

#[async_trait]
impl NativeImageResolver for FakeResolver {
    async fn resolve(
        &self,
        image: &ImageInput,
        _cancel: &CancellationToken,
    ) -> Result<ResolvedImage, NativeRefusal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        Ok(ResolvedImage {
            media_type: image.media_type.clone(),
            bytes: self.bytes.clone().unwrap_or_else(|| PNG.to_vec()),
        })
    }
}

fn image_target(enabled: bool) -> NativeExecutionTarget {
    let mut target = native_target(NativeProfile::PlainChat, false);
    target.content.images = enabled;
    target.capabilities.flags.insert(
        "image-input".into(),
        CapabilityState::Capable {
            reason: "floor met".into(),
        },
    );
    target
}

fn image_input(bytes: &[u8]) -> TurnInput {
    let mut input = fresh_input();
    input.images.push(ImageInput {
        reference: "file-1".into(),
        media_type: "image/png".into(),
        content_identity: sha256_hex(bytes),
    });
    input
}

async fn run(
    h: &Harness,
    target: &NativeExecutionTarget,
    input: &TurnInput,
    resolver: Option<Arc<FakeResolver>>,
) -> HostResult<()> {
    h.submit("img", &payload(target, input, None)).await;
    let claimed = h.claim("img").await;
    let mut executor = h.executor();
    executor.options.image_resolver = resolver.map(|r| r as Arc<dyn NativeImageResolver>);
    executor
        .execute(h.context(&claimed, CancellationToken::new(), CancellationToken::new()))
        .await
}

#[tokio::test]
async fn verified_image_bytes_reach_stdin() {
    let h = harness();
    h.shared
        .queue(&[r#"{"e":"init","s":"vendor-1","m":"sonnet-x"}"#]);
    h.shared.set_outcome(Shared::completed("vendor-1", "a cat"));
    let resolver = Arc::new(FakeResolver::default());
    run(
        &h,
        &image_target(true),
        &image_input(PNG),
        Some(resolver.clone()),
    )
    .await
    .expect("turn completes");
    let mut expected = b"hello|image/png|".to_vec();
    expected.extend_from_slice(PNG);
    assert_eq!(h.shared.delivered.lock().unwrap().as_slice(), [expected]);
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
    // The durable payload holds the reference, never the bytes.
    let task = h.store.get_task("img").await.unwrap().unwrap();
    let stored = task.payload[TURN_INPUT_PAYLOAD_KEY].to_string();
    assert!(stored.contains("file-1") && !stored.contains("image-bytes"));
}

#[tokio::test]
async fn text_only_turn_never_calls_the_resolver() {
    let h = harness();
    h.shared
        .queue(&[r#"{"e":"init","s":"vendor-1","m":"sonnet-x"}"#]);
    h.shared.set_outcome(Shared::completed("vendor-1", "hi"));
    let resolver = Arc::new(FakeResolver::default());
    run(
        &h,
        &image_target(false),
        &fresh_input(),
        Some(resolver.clone()),
    )
    .await
    .expect("turn completes");
    assert_eq!(
        h.shared.delivered.lock().unwrap().as_slice(),
        [b"hello".to_vec()]
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
}

async fn refused(
    target: &NativeExecutionTarget,
    input: &TurnInput,
    resolver: Option<Arc<FakeResolver>>,
) -> (Option<String>, Option<bool>) {
    let h = harness();
    let error = run(&h, target, input, resolver)
        .await
        .expect_err("must refuse");
    assert_eq!(
        h.shared.spawn_count.load(Ordering::SeqCst),
        0,
        "refused before spawn"
    );
    Harness::failure(error)
}

#[tokio::test]
async fn images_without_a_resolver_are_refused_before_spawn() {
    let (code, retryable) = refused(&image_target(true), &image_input(PNG), None).await;
    assert_eq!(code.as_deref(), Some("image_resolver_missing"));
    assert_eq!(retryable, Some(false));
}

#[tokio::test]
async fn images_on_a_text_only_target_are_refused() {
    let resolver = Arc::new(FakeResolver::default());
    let (code, _) = refused(&image_target(false), &image_input(PNG), Some(resolver)).await;
    assert_eq!(code.as_deref(), Some("image_input_not_enabled"));
}

#[tokio::test]
async fn changed_bytes_are_refused_by_digest() {
    let resolver = Arc::new(FakeResolver {
        bytes: Some(b"someone else's picture".to_vec()),
        ..FakeResolver::default()
    });
    let (code, retryable) = refused(&image_target(true), &image_input(PNG), Some(resolver)).await;
    assert_eq!(code.as_deref(), Some("image_identity_mismatch"));
    assert_eq!(retryable, Some(false));
}

#[tokio::test]
async fn images_over_the_stdin_budget_are_refused_before_spawn() {
    // The harness stdin budget is 1 MiB; 900 KiB is ~1.2 MiB as base64.
    let big = vec![7u8; 900 * 1024];
    let resolver = Arc::new(FakeResolver {
        bytes: Some(big.clone()),
        ..FakeResolver::default()
    });
    let (code, _) = refused(&image_target(true), &image_input(&big), Some(resolver)).await;
    assert_eq!(code.as_deref(), Some("image_stdin_budget_exceeded"));
}

#[tokio::test]
async fn whole_frame_over_the_stdin_budget_is_refused_before_spawn() {
    // The image fits the budget on its own; the text pushes the frame over.
    let picture = vec![7u8; 600 * 1024];
    let resolver = Arc::new(FakeResolver {
        bytes: Some(picture.clone()),
        ..FakeResolver::default()
    });
    let mut input = image_input(&picture);
    input.text = "x".repeat(500 * 1024);
    let (code, _) = refused(&image_target(true), &input, Some(resolver)).await;
    assert_eq!(code.as_deref(), Some("image_stdin_budget_exceeded"));
}

#[tokio::test]
async fn retryable_resolver_refusal_is_transient() {
    let resolver = Arc::new(FakeResolver {
        refusal: Some(NativeRefusal::new("file_store_busy", "try later", true)),
        ..FakeResolver::default()
    });
    let (code, retryable) = refused(&image_target(true), &image_input(PNG), Some(resolver)).await;
    assert_eq!(code.as_deref(), Some("file_store_busy"));
    assert_eq!(retryable, Some(true));
}
