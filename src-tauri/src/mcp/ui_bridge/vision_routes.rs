//! Vision-pipeline HTTP handlers under `/ui-bridge/vision/*`.
//!
//! Phase 2+3 of the UI Bridge Vision Pipeline plan
//! (`plans/2026-05-13-ui-bridge-vision-pipeline-plan.md`).
//!
//! Phase 2 replaced the deleted runner-direct screenshot/annotated-screenshot/
//! element-screenshot family with a single contract-aware capture surface
//! backed by [`qontinui_vision_core`].
//!
//! Phase 3 added the read-side cache layer, bounded-concurrency permits, and
//! mutation-keyed invalidation. The flow is now: compose cache key from
//! `(mutation_id, request shape)`; on hit, return cached bytes; on miss,
//! acquire a permit from `state.vision_capture_semaphore` (size 2) around
//! the xcap `spawn_blocking`, run the pipeline, then `vision_cache.put()`.
//! `force=true` bypasses the read-side; control handlers (click, type)
//! bump `vision_mutation_id` so subsequent cache lookups produce a fresh
//! key and re-render.

use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use image::RgbaImage;
use qontinui_vision_core::{
    contract::EncodedFormat, AlphaPolicy, Annotation, AnnotationStyle, CacheProvenance, Frame,
    FrameSource, Observation, ObservationCoverage, ObservationState, ObservationStatus,
    OutputContract, Pipeline, Producer, Provenance, RedactKind, RedactRegion, Region,
    ResizeStrategy, Stage, UnknownCode, UnmeasuredDimension,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::Digest;
use tracing::{debug, info, warn};

use super::screenshots::lookup_element_normalized_rect;
use super::vision_ai::{self, OcrClient, VlmClient};
use super::vision_capture_access::capture_access;
use super::vision_frame_source::resolve_frame_provider;
use crate::mcp::envelope::{RequestHints, UiBridgeJson};
use crate::mcp::types::{api_error, api_error_detailed, ApiResponse, ApiState};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ============================================================================
// Request / response shapes (mirrors plan §3.2)
// ============================================================================

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegionRequest {
    /// Signed origin — mirrors [`Region`]. A caller may legitimately name a
    /// rectangle whose top-left sits left of / above the frame origin (an
    /// off-viewport element bbox, a secondary monitor in a virtual desktop).
    /// Crop rejects such a region; annotate/redact clamp it to the frame.
    pub x: i32,
    pub y: i32,
    /// Unsigned extent — a negative width/height is meaningless.
    #[serde(alias = "width")]
    pub w: u32,
    #[serde(alias = "height")]
    pub h: u32,
}

impl From<RegionRequest> for Region {
    fn from(r: RegionRequest) -> Self {
        Region {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationRequest {
    pub region: RegionRequest,
    #[serde(default)]
    pub label: Option<String>,
    /// RGBA border color, e.g. `[255, 51, 51, 255]`. Defaults to `DEFAULT_RED`.
    #[serde(default)]
    pub border_color: Option<[u8; 4]>,
    /// Border thickness in pixels. Defaults to 2.
    #[serde(default)]
    pub border_thickness: Option<u32>,
    /// Optional fill color (RGBA).
    #[serde(default)]
    pub fill_color: Option<[u8; 4]>,
}

impl From<AnnotationRequest> for Annotation {
    fn from(req: AnnotationRequest) -> Self {
        let style = AnnotationStyle {
            border_color: req
                .border_color
                .unwrap_or(AnnotationStyle::DEFAULT_RED.border_color),
            border_thickness: req
                .border_thickness
                .unwrap_or(AnnotationStyle::DEFAULT_RED.border_thickness),
            fill_color: req.fill_color,
            label_color: AnnotationStyle::DEFAULT_RED.label_color,
        };
        Annotation {
            region: req.region.into(),
            label: req.label,
            style,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum RedactSpecRequest {
    #[serde(rename = "blur")]
    Blur { region: RegionRequest, sigma: f32 },
    #[serde(rename = "pixelate")]
    Pixelate {
        region: RegionRequest,
        block_size: u32,
    },
    #[serde(rename = "fill")]
    Fill {
        region: RegionRequest,
        color: [u8; 4],
    },
}

impl From<RedactSpecRequest> for RedactRegion {
    fn from(req: RedactSpecRequest) -> Self {
        match req {
            RedactSpecRequest::Blur { region, sigma } => RedactRegion {
                region: region.into(),
                kind: RedactKind::Blur { sigma },
            },
            RedactSpecRequest::Pixelate { region, block_size } => RedactRegion {
                region: region.into(),
                kind: RedactKind::Pixelate { block_size },
            },
            RedactSpecRequest::Fill { region, color } => RedactRegion {
                region: region.into(),
                kind: RedactKind::Fill(color),
            },
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureRequest {
    /// Pixel-space rect to crop after capture.
    #[serde(default)]
    pub region: Option<RegionRequest>,
    /// Element id; resolves to a normalized rect via the runner's existing
    /// `discover` snapshot, then converted to pixel-space.
    #[serde(default)]
    pub element: Option<String>,
    /// Contract name. `"claude"` (default), `"webp"`, or `"png_strict"`.
    #[serde(default)]
    pub contract: Option<String>,
    /// Overlay rectangles + labels.
    #[serde(default)]
    pub annotations: Option<Vec<AnnotationRequest>>,
    /// Phase 3+ selector for auto-deriving annotations from elements. Phase 2
    /// returns 400 when present (see `vision/annotate`).
    #[serde(default)]
    pub annotate_elements: Option<serde_json::Value>,
    /// Per-region pixel obfuscation.
    #[serde(default)]
    pub redact: Option<Vec<RedactSpecRequest>>,
    /// Bypass the read-side cache (still updates on write).
    #[serde(default)]
    pub force: Option<bool>,
    /// Multi-output fan-out (plan §3.4): a single xcap capture feeds N
    /// derived pipelines. When present, the top-level capture fields
    /// (region, element, etc) are ignored and the response shape becomes
    /// `{ captures: { name: CaptureResponse } }`.
    #[serde(default)]
    pub captures: Option<Vec<NamedCapture>>,
    /// Optional frame source. `None` (default) captures the runner's own
    /// desktop window (legacy behavior). A device/app id sources the frame
    /// from that target instead — see [`super::vision_frame_source`].
    /// Participates in the cache key via the request's `Debug` formatting.
    #[serde(default)]
    pub target: Option<String>,
    /// `true` returns the encoded bytes as `base64` in the response (capped
    /// at [`super::vision_capture_access::INLINE_MAX_BYTES`]; over the cap the
    /// request gets a 413 `INLINE_TOO_LARGE` naming `url`). The handlers
    /// `take()` it before composing the cache key, so it never splits a cache
    /// entry. In multi-output mode it applies to every output.
    #[serde(default)]
    pub inline: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedCapture {
    pub name: String,
    #[serde(default)]
    pub region: Option<RegionRequest>,
    #[serde(default)]
    pub element: Option<String>,
    #[serde(default)]
    pub contract: Option<String>,
    #[serde(default)]
    pub annotations: Option<Vec<AnnotationRequest>>,
    #[serde(default)]
    pub redact: Option<Vec<RedactSpecRequest>>,
}

impl From<&NamedCapture> for CaptureRequest {
    fn from(n: &NamedCapture) -> Self {
        CaptureRequest {
            region: n.region.clone(),
            element: n.element.clone(),
            contract: n.contract.clone(),
            annotations: n.annotations.clone(),
            annotate_elements: None,
            redact: n.redact.clone(),
            force: None,
            captures: None,
            // Parent `target` is threaded through `do_multi_capture` separately,
            // not via NamedCapture (which carries no per-capture target).
            target: None,
            // Parent `inline` is threaded through `do_multi_capture` too.
            inline: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureResponse {
    /// Relative HTTP path serving the bytes: `/ui-bridge/vision/cache/<sha256>`
    /// ([`super::vision_capture_access::cache_url`]). Works through every door
    /// (loopback, relay, remote) — resolve it against the runner origin.
    pub url: String,
    /// Standard base64 of the encoded bytes — present only when the request
    /// set `inline: true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    /// Hex SHA-256 of the cache KEY (`v=1|mut=<mutation_id>|req=<request>`),
    /// NOT of the image bytes: identical images under different keys differ.
    /// It names the cache entry `url` serves.
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    /// Lower-case extension: `"jpeg"` | `"webp"` | `"png"`.
    pub format: String,
    /// Name of the [`OutputContract`] used (`claude_vision_v1`, etc).
    pub contract: String,
    /// Capture backend that produced the underlying frame, when known.
    /// `"Webview2CapturePreview"` | `"MonitorCrop"`; `None` for device /
    /// synthetic frames where no runner-window backend applies.
    #[serde(rename = "captureBackend", skip_serializing_if = "Option::is_none")]
    pub capture_backend: Option<String>,
}

/// Response envelope for `vision/capture` and `vision/annotate`. Single-output
/// requests get a flat [`CaptureResponse`]; multi-output requests (with
/// `captures: [...]` in the body) get `{ captures: { name: CaptureResponse } }`.
/// Untagged serialization → clients dispatch on presence of `captures` key.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum VisionCaptureResp {
    Single(CaptureResponse),
    Multi {
        captures: std::collections::HashMap<String, CaptureResponse>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSpec {
    #[serde(default)]
    pub region: Option<RegionRequest>,
    #[serde(default)]
    pub element: Option<String>,
    #[serde(default)]
    pub contract: Option<String>,
    #[serde(default)]
    pub annotations: Option<Vec<AnnotationRequest>>,
    #[serde(default)]
    pub redact: Option<Vec<RedactSpecRequest>>,
}

impl From<CaptureSpec> for CaptureRequest {
    fn from(s: CaptureSpec) -> Self {
        CaptureRequest {
            region: s.region,
            element: s.element,
            contract: s.contract,
            annotations: s.annotations,
            annotate_elements: None,
            redact: s.redact,
            force: None,
            captures: None,
            // `CaptureSpec` carries no target; callers (diff, baseline) set it
            // explicitly on the produced `CaptureRequest` when needed.
            target: None,
            inline: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffRequest {
    pub baseline: CaptureSpec,
    pub comparison: CaptureSpec,
    /// `"side_by_side"` | `"overlay"` | `"delta"`. Phase 2 honors `delta`
    /// (pixel-by-pixel diff returned as a PNG) and falls back to `delta` for
    /// the other modes — clustering / side-by-side composition is Phase 3.
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional frame source for *both* baseline and comparison captures.
    /// `None` (default) = runner desktop. See [`super::vision_frame_source`].
    #[serde(default)]
    pub target: Option<String>,
}

impl RequestHints for DiffRequest {
    fn shape_error_suggestions() -> Option<Vec<String>> {
        Some(vec![
            "Required fields: `baseline` and `comparison` (CaptureSpec objects with optional \
             `region`, `element`, `contract`, `annotations`, `redact`). \
             Optional: `mode` (default \"delta\"), `target` (device/app id)."
                .to_string(),
        ])
    }
    fn shape_error_data() -> Option<serde_json::Value> {
        Some(serde_json::json!({ "allowedModes": ["delta", "overlay", "side_by_side"] }))
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffResponse {
    #[serde(flatten)]
    pub capture: CaptureResponse,
    /// Fraction of pixels that differ above the per-channel tolerance.
    pub pixel_delta_ratio: f64,
    /// Bounding rectangle of all changed pixels. Naive single-rect for Phase 2.
    pub changed_regions: Vec<RegionRequest>,
}

/// `POST /ui-bridge/vision/extract` request shape (plan §3.2). OCR
/// extraction — image goes to a model, only text + bbox come back.
/// No pixels in the response.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractRequest {
    #[serde(default)]
    pub region: Option<RegionRequest>,
    #[serde(default)]
    pub element: Option<String>,
    /// Language hint; passed through to the model. Empty / unset = model
    /// default (usually English-biased).
    #[serde(default)]
    pub lang: Option<String>,
    /// Drop blocks below this confidence. Default 0.5.
    #[serde(default)]
    pub min_confidence: Option<f64>,
    /// Bypass the read-side cache.
    #[serde(default)]
    pub force: Option<bool>,
    /// Optional frame source. `None` (default) = runner desktop. See
    /// [`super::vision_frame_source`]. Participates in the cache key.
    #[serde(default)]
    pub target: Option<String>,
}

/// The measured value of `POST /ui-bridge/vision/extract`, carried inside an
/// [`Observation`] (plan
/// `2026-09-20-ui-bridge-observations-distinguish-cannot-see-from-not-present-and-carry-provenance`,
/// Phase 2). No pixels.
///
/// Present only under `status: "measured"`. The other two answers carry no
/// value at all: `absent` ("the model looked, with full coverage, and saw no
/// text") and `unknown` (with a typed `unknown.code`: `below_confidence_floor`,
/// `model_reply_unparseable`, `producer_failed`, `app_unreachable`).
///
/// **`provenance.confidence` departs from the envelope's reading here.** The
/// envelope defines `confidence: null` as "a deduction, not an estimate";
/// every extract answer rests on an OCR model's estimate. A `measured` answer
/// stamps the weakest kept block's confidence. An `absent` answer (the model
/// returned no text block, or only whitespace/duplicates) and an `unknown`
/// one carry `null` because the model reported NO number to stamp — not
/// because the answer was deduced. Read `null` on this route as "no
/// confidence was reported", never as "certain".
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractValue {
    pub blocks: Vec<vision_ai::OcrBlock>,
    /// Block texts joined by newline in scan order (top-to-bottom). Useful
    /// for `contains` / `regex` searches without walking the bbox list.
    pub aggregate_text: String,
    /// How many raw model blocks each post-processing step removed. A
    /// non-zero `belowConfidence` is also named in
    /// `provenance.coverage.unmeasured` — text the model saw and was not sure
    /// of was not ruled out.
    ///
    /// The model alias, capture backend and target live in
    /// `provenance.source`; "served from cache" lives in `provenance.cache`.
    pub dropped: vision_ai::DroppedBlocks,
}

/// `POST /ui-bridge/vision/describe` request shape (plan §3.2). VLM
/// caption / Q&A — same no-pixels-in-response contract as extract.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DescribeRequest {
    #[serde(default)]
    pub region: Option<RegionRequest>,
    #[serde(default)]
    pub element: Option<String>,
    /// Optional addendum to the canonical VLM system prompt. e.g.,
    /// `"Focus on the terminal area."`. The agent's actual question
    /// can also be phrased here.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Caller-cap on caption length. Default 256.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub force: Option<bool>,
    /// Optional frame source. `None` (default) = runner desktop. See
    /// [`super::vision_frame_source`]. Participates in the cache key.
    #[serde(default)]
    pub target: Option<String>,
}

/// The measured value of `POST /ui-bridge/vision/describe`, carried inside an
/// [`Observation`]. No pixels.
///
/// **`provenance.confidence` departs from the envelope's reading here.** The
/// envelope defines `confidence: null` as "a deduction, not an estimate";
/// every describe answer rests on a VLM's estimate. Only a structured twin
/// that passed strict validation carries a model-reported number, and that
/// number is stamped on the outer answer and on `structured`. A prose-only
/// reply (`structured` absent) and an invalid twin (`structured` unknown —
/// its self-reported number is not trusted, since the twin failed
/// validation) carry `null` because no usable number was reported, not
/// because the caption was deduced.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DescribeValue {
    /// Human-readable caption. Retained as a deliberate dual-audience
    /// feature (plan goal #3).
    pub description: String,
    /// Closed-schema machine twin of `description` (plan §8 Phase 4), as its
    /// own observation so its two missing states stay apart: `absent` when
    /// the VLM answered prose-only (no twin offered), `unknown` with
    /// `model_reply_unparseable` when a twin was offered and failed strict
    /// validation.
    ///
    /// The model alias and the endpoint's token accounting live in
    /// `provenance.source` (`model`, `tokens` — `null` when the endpoint
    /// reported none).
    pub structured: Observation<vision_ai::VlmStructuredSummary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawRequest {
    #[serde(default)]
    pub region: Option<RegionRequest>,
    #[serde(default)]
    pub element: Option<String>,
    /// Audit reason — required when the gate env is on.
    pub reason: Option<String>,
    /// Optional frame source. `None` (default) = runner desktop. See
    /// [`super::vision_frame_source`]. Participates in the cache key.
    #[serde(default)]
    pub target: Option<String>,
    /// `true` returns the PNG bytes as `base64` (see
    /// [`CaptureRequest::inline`]). Taken before the cache key is composed.
    #[serde(default)]
    pub inline: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    pub pipeline_version: &'static str,
    /// Live count from `VisionCaptureSemaphore::available_permits()` — 0 to 2.
    pub available_slots: u32,
    pub cache_size_bytes: u64,
    pub cache_entry_count: usize,
    /// Cumulative since process start.
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_evictions: u64,
    pub cache_max_bytes: u64,
    /// Current value of the monotonic mutation counter. Bumped by
    /// control/click, control/type, control/navigate.
    pub mutation_id: u64,
    /// Cumulative runner-window frames served by the WebView2 CapturePreview
    /// backend since process start.
    pub vision_capture_preview_count: u64,
    /// Cumulative runner-window frames served by the monitor-crop fallback
    /// backend since process start.
    pub vision_monitor_crop_count: u64,
    /// Reason string for the most recent CapturePreview→monitor-crop fallback,
    /// or `None` if no fallback has occurred this session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision_last_fallback_reason: Option<String>,
    /// RFC3339 timestamp of the most recent fallback, or `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision_last_fallback_at: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationOccurredResponse {
    /// The new mutation_id after the bump. Caller can pin this to verify
    /// subsequent captures see post-mutation state.
    pub mutation_id: u64,
}

// ============================================================================
// Capture helpers — xcap → image::RgbaImage → vision_core::Frame
// ============================================================================

/// Capture the runner window and return a vision-core [`Frame`].
///
/// On Windows, tries the occlusion-immune WebView2 `CapturePreview` path first
/// (`screenshots::capture_webview_contents`); on any error it falls back to the
/// monitor-crop path (`screenshots::capture_runner_window_crop`, the single
/// shared crop fn — formerly duplicated here as `capture_runner_window_rgba`).
///
/// Acquires a permit from `state.vision_capture_semaphore` around *whichever*
/// backend runs. xcap is GDI-bound on Windows and exhibits the "fits-2-
/// parallel-then-thrashes" pattern documented in `proj_supervisor_build_pool.md`
/// — the bounded permit pool (size 2) prevents thrash under multi-agent load;
/// it is harmless overhead for CapturePreview.
pub(super) async fn capture_runner_window_frame(state: &Arc<ApiState>) -> Result<Frame, String> {
    capture_runner_window(state, true).await
}

/// [`capture_runner_window_frame`] for a caller already holding the capture
/// permits — the `captureTextHidden` arm, which takes them before frame A and
/// holds them through frame B.
async fn capture_runner_window_frame_permitted(state: &Arc<ApiState>) -> Result<Frame, String> {
    capture_runner_window(state, false).await
}

/// The runner-window capture: the window probe first, then (when
/// `take_permit`) a permit from `state.vision_capture_semaphore`, then the
/// backend ladder.
async fn capture_runner_window(state: &Arc<ApiState>, take_permit: bool) -> Result<Frame, String> {
    use tauri::Manager;

    let window = state
        .app_handle
        .get_webview_window(qontinui_runner_lib::get_main_window_label())
        .ok_or_else(|| "Runner window not found".to_string())?;
    // BOUNDED (see `window_probe`): `scale_factor` / `inner_position` /
    // `inner_size` are blocking event-loop round-trips. Bare, from this
    // `async fn`, they parked a tokio WORKER thread whenever the UI thread
    // was wedged — and this is the vision capture path, which agents hit
    // continuously, so it was the highest-traffic route into that hang.
    let geometry = super::window_probe::geometry(&window)
        .await
        .map_err(|e| e.to_string())?;

    // The probe above runs BEFORE the permit is taken, so a caller queued for a
    // permit does not hold one across a blocking event-loop round-trip. The
    // trade-off: if the window moves or resizes while this waits, the
    // monitor-crop fallback crops at the probed (stale) geometry. CapturePreview
    // reads the webview itself and is unaffected.
    let _permit = if take_permit {
        Some(
            state
                .vision_capture_semaphore
                .acquire()
                .await
                .map_err(|e| format!("capture semaphore acquire: {}", e))?,
        )
    } else {
        None
    };

    let scale = geometry.scale;
    let x = geometry.x;
    let y = geometry.y;
    let w = geometry.width;
    let h = geometry.height;

    // Prefer occlusion-immune WebView2 CapturePreview on Windows.
    #[cfg(windows)]
    {
        // Fault-injection seam (plan 2026-06-07-fleet-capture-backend-
        // telemetry.md work item 4): when `QONTINUI_VISION_FORCE_CAPTURE_FAIL`
        // is set, short-circuit the CapturePreview backend to an `Err` so the
        // monitor-crop fallback ladder runs even when CapturePreview would have
        // succeeded. This is the only way the fallback path gets exercised
        // before a user's machine does it for real (a WebView2 runtime
        // regression). House style: env-flag read at the call site, like
        // `QONTINUI_VISION_RAW`. The fallback ladder is Windows-only, so the
        // flag lives inside the `#[cfg(windows)]` block.
        let capture_result: Result<Vec<u8>, String> =
            if std::env::var("QONTINUI_VISION_FORCE_CAPTURE_FAIL").is_ok() {
                Err("forced: QONTINUI_VISION_FORCE_CAPTURE_FAIL".to_string())
            } else {
                super::screenshots::capture_webview_contents(state).await
            };
        match capture_result {
            Ok(png) => match image::load_from_memory(&png) {
                Ok(img) => {
                    // Was a second `scale_factor()` event-loop round-trip.
                    // `scale` above already came from the bounded probe in
                    // this same function microseconds earlier, so re-asking
                    // bought nothing and added one more unbounded blocking
                    // call to the hot vision path.
                    let scale_factor = scale;
                    state
                        .vision_capture_preview_count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Ok(Frame::from_rgba(
                        img.to_rgba8(),
                        FrameSource {
                            kind: qontinui_vision_core::FrameSourceKind::Window,
                            scale_factor,
                            captured_at: chrono::Utc::now(),
                            capture_backend: Some(
                                qontinui_vision_core::CaptureBackend::Webview2CapturePreview,
                            ),
                        },
                    ));
                }
                Err(e) => {
                    let reason = format!("CapturePreview PNG decode failed: {}", e);
                    record_capture_fallback(state, &reason);
                }
            },
            Err(e) => {
                let reason = format!("CapturePreview capture failed: {}", e);
                record_capture_fallback(state, &reason);
            }
        }
    }

    let (rgba, monitor_scale) = spawn_blocking_tracked(move || {
        super::screenshots::capture_runner_window_crop(x, y, w, h, scale)
    })
    .await
    .map_err(|e| format!("capture task join error: {}", e))??;

    state
        .vision_monitor_crop_count
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(Frame::from_rgba(
        rgba,
        FrameSource {
            kind: qontinui_vision_core::FrameSourceKind::Window,
            scale_factor: monitor_scale,
            captured_at: chrono::Utc::now(),
            capture_backend: Some(qontinui_vision_core::CaptureBackend::MonitorCrop),
        },
    ))
}

/// Record a CapturePreview→monitor-crop fallback: store the reason + timestamp
/// for `vision/health`, and log it. The FIRST fallback this session is promoted
/// to `info!` (so backend degradation reaches the supervisor stream without
/// enabling debug logging); subsequent fallbacks stay `warn!`.
///
/// Thin `ApiState` adapter over [`record_capture_fallback_inner`], which holds
/// the testable decision/recording logic (the live capture path needs a real
/// webview window, so the full `capture_runner_window_frame` can't be unit-
/// tested — see the test module).
fn record_capture_fallback(state: &Arc<ApiState>, reason: &str) {
    record_capture_fallback_inner(
        &state.vision_last_fallback,
        &state.vision_capture_fallback_seen,
        reason,
    );
}

/// Decision/recording layer for a capture fallback, decoupled from `ApiState`
/// so it can be unit-tested with bare `Arc`s. Stores the reason + timestamp
/// into `last_fallback` and flips `fallback_seen` (INFO-once): the FIRST call
/// this session returns having logged at `info!`, subsequent calls at `warn!`.
/// Returns `true` iff this was the first fallback (the INFO-once edge), so
/// callers/tests can assert the flip happened exactly once.
fn record_capture_fallback_inner(
    last_fallback: &std::sync::Mutex<Option<(String, chrono::DateTime<chrono::Utc>)>>,
    fallback_seen: &std::sync::atomic::AtomicBool,
    reason: &str,
) -> bool {
    let now = chrono::Utc::now();
    if let Ok(mut guard) = last_fallback.lock() {
        *guard = Some((reason.to_string(), now));
    }
    let first = !fallback_seen.swap(true, std::sync::atomic::Ordering::Relaxed);
    if first {
        info!(
            "{}; falling back to monitor-crop (first this session)",
            reason
        );
    } else {
        warn!("{}; falling back to monitor-crop", reason);
    }
    first
}

/// Compose the cache key for a capture request. Folds in the current
/// mutation_id (bumped by control/click/type/navigate) so any state-
/// changing action transparently busts cache entries — no clock-based
/// TTL, no time-based staleness window. The pipeline-shape parameters
/// (contract, region, element, annotations, redact) all participate via
/// Debug-format hashing so any parameter change flips the key.
fn compose_capture_cache_key(state: &Arc<ApiState>, req: &CaptureRequest) -> [u8; 32] {
    capture_cache_key(
        state
            .vision_mutation_id
            .load(std::sync::atomic::Ordering::Relaxed),
        req,
    )
}

/// [`compose_capture_cache_key`] over an already-read mutation id.
fn capture_cache_key(mut_id: u64, req: &CaptureRequest) -> [u8; 32] {
    let s = format!("v=1|mut={mut_id}|req={req:?}");
    qontinui_vision_core::sha256_of(s.as_bytes())
}

/// Bump the mutation counter — call from any handler that performs a UI
/// action that could move rendered pixels (click, type, navigate). Subsequent
/// cache lookups produce a different key, so the next `vision/capture`
/// always re-renders. Uses Relaxed ordering: monotonic counter, no
/// cross-thread happens-before constraints needed.
pub fn bump_mutation_id(state: &Arc<ApiState>) {
    state
        .vision_mutation_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

// ============================================================================
// Pipeline assembly
// ============================================================================

fn resolve_contract(name: Option<&str>) -> Result<OutputContract, String> {
    match name.unwrap_or("claude").to_lowercase().as_str() {
        "claude" | "claude_vision_v1" => Ok(OutputContract::CLAUDE_VISION_V1),
        "webp" | "webp_lossy" => Ok(OutputContract::WEBP_LOSSY),
        "png_strict" | "png" => Ok(OutputContract::PNG_STRICT),
        other => Err(format!("unknown contract '{}'", other)),
    }
}

/// Pick the first allowed format from a contract. Pipeline's contract has at
/// least one entry — we just take the head.
fn pick_format(contract: &OutputContract) -> Result<EncodedFormat, String> {
    contract
        .allowed_formats
        .first()
        .copied()
        .ok_or_else(|| format!("contract {} has no allowed_formats", contract.name))
}

fn extension_for(fmt: EncodedFormat) -> &'static str {
    match fmt {
        EncodedFormat::Jpeg { .. } => "jpeg",
        EncodedFormat::Webp { .. } => "webp",
        EncodedFormat::Png => "png",
    }
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "jpeg" | "jpg" => "image/jpeg",
        "webp" => "image/webp",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

/// Convert a normalized 0-1 rect into a pixel-space [`Region`] given a frame's
/// dimensions. Clamps to the frame bounds and rounds half-pixel edges away
/// from zero. Returns `None` if the resulting region is empty.
fn normalized_to_region(
    rect: &crate::vision::types::NormalizedRect,
    width: u32,
    height: u32,
) -> Option<Region> {
    let img_w = width as f64;
    let img_h = height as f64;
    let x = (rect.x as f64 * img_w).round().max(0.0) as u32;
    let y = (rect.y as f64 * img_h).round().max(0.0) as u32;
    let w = (rect.width as f64 * img_w).round().max(0.0) as u32;
    let h = (rect.height as f64 * img_h).round().max(0.0) as u32;
    let w = w.min(width.saturating_sub(x));
    let h = h.min(height.saturating_sub(y));
    if w == 0 || h == 0 {
        return None;
    }
    // A normalized rect is 0-1 by construction and clamped at 0 above, so the
    // origin is always non-negative and fits the signed `Region` field.
    Some(Region {
        x: x as i32,
        y: y as i32,
        w,
        h,
    })
}

/// Resolve the optional crop region from a [`CaptureRequest`].
async fn resolve_crop_region(
    state: &Arc<ApiState>,
    region: &Option<RegionRequest>,
    element: &Option<String>,
    frame_w: u32,
    frame_h: u32,
) -> Result<Option<Region>, (StatusCode, String)> {
    if let Some(rr) = region {
        let r: Region = rr.clone().into();
        if !r.fits_in(frame_w, frame_h) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "region ({},{}) {}x{} does not fit in frame {}x{}",
                    r.x, r.y, r.w, r.h, frame_w, frame_h
                ),
            ));
        }
        return Ok(Some(r));
    }
    if let Some(id) = element {
        let rect = lookup_element_normalized_rect(state, id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
            .ok_or_else(|| {
                (
                    StatusCode::NOT_FOUND,
                    format!("element_not_found: '{}'", id),
                )
            })?;
        let region = normalized_to_region(&rect, frame_w, frame_h).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!(
                    "element '{}' resolved to zero-area rect (rect=({:.3},{:.3},{:.3},{:.3}), \
                     frame {}x{})",
                    id, rect.x, rect.y, rect.width, rect.height, frame_w, frame_h
                ),
            )
        })?;
        return Ok(Some(region));
    }
    Ok(None)
}

/// Build a pipeline honoring the requested contract.
fn build_pipeline(
    contract: OutputContract,
    crop: Option<Region>,
    annotations: Vec<Annotation>,
    redact: Vec<RedactRegion>,
) -> Pipeline {
    let mut p = Pipeline::new();
    if let Some(r) = crop {
        p = p.push(Stage::CropRegion(r));
    }
    if let AlphaPolicy::Flatten(bg) = contract.alpha_policy {
        p = p.push(Stage::FlattenAlpha(bg));
    }
    if contract.max_long_edge != u32::MAX {
        p = p.push(Stage::Resize(ResizeStrategy::LongEdge(
            contract.max_long_edge,
        )));
    }
    if !annotations.is_empty() {
        p = p.push(Stage::Annotate(annotations));
    }
    if !redact.is_empty() {
        p = p.push(Stage::Redact(redact));
    }
    p = p.push(Stage::StripMetadata);
    let format = pick_format(&contract).expect("contract has at least one format");
    p = p.push(Stage::Encode(format));
    p = p.push(Stage::Verify(contract));
    p
}

/// Build a contract-free pipeline for `vision/raw` (no Verify, raw PNG).
fn build_raw_pipeline(crop: Option<Region>) -> Pipeline {
    let mut p = Pipeline::new();
    if let Some(r) = crop {
        p = p.push(Stage::CropRegion(r));
    }
    p = p.push(Stage::Encode(EncodedFormat::Png));
    p
}

// ============================================================================
// Cache lookup (for the GET-by-sha256 streaming handler)
// ============================================================================

/// Find the cached image file `<sha>.<ext>` directly under `dir`, returning its
/// path and extension. Cache entries are always flat files at the cache root, so
/// a single `read_dir` + prefix match suffices.
///
/// `dir` MUST be the `VisionCache`'s own absolute root
/// (`state.vision_cache.root()`, built by
/// [`super::vision_capture_access::vision_cache_root_from`]). A previous version
/// resolved a bare relative directory name against the process CWD, so every
/// GET-by-sha 404'd with "cache empty" even though `VisionCache::put` had
/// written the file under the absolute root.
pub(super) fn find_cache_file(
    dir: &StdPath,
    sha: &str,
) -> std::io::Result<Option<(PathBuf, String)>> {
    let prefix = format!("{}.", sha);
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(ext) = name.strip_prefix(&prefix) {
            return Ok(Some((entry.path(), ext.to_string())));
        }
    }
    Ok(None)
}

// ============================================================================
// Handlers
// ============================================================================

/// `POST /ui-bridge/vision/capture` — replaces `/control/screenshot`. When
/// the request body has `captures: [...]`, dispatches to the multi-output
/// path (single xcap → N pipelines via [`qontinui_vision_core::multi_run`]);
/// otherwise produces a single output.
async fn vision_capture_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<CaptureRequest>>,
) -> Result<Json<ApiResponse<VisionCaptureResp>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut req = body.map(|b| b.0).unwrap_or_default();
    let inline = req.inline.take().unwrap_or(false);
    if let Some(captures) = req.captures.take() {
        let force = req.force.unwrap_or(false);
        let captures_map = do_multi_capture(&state, captures, force, &req.target, inline).await?;
        return Ok(Json(ApiResponse::success(VisionCaptureResp::Multi {
            captures: captures_map,
        })));
    }
    let resp = do_capture(&state, req, false, inline).await?;
    Ok(Json(ApiResponse::success(VisionCaptureResp::Single(resp))))
}

/// `POST /ui-bridge/vision/annotate` — alias for `capture` with an explicit
/// annotations array. Phase 2 rejects the `annotate_elements` selector form
/// (auto-deriving annotations from a `discover` snapshot is Phase 3+).
async fn vision_annotate_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<CaptureRequest>>,
) -> Result<Json<ApiResponse<VisionCaptureResp>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mut req = body.map(|b| b.0).unwrap_or_default();
    let inline = req.inline.take().unwrap_or(false);
    if req.annotate_elements.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(
                "annotate_elements selector is not implemented — \
                 pass an explicit `annotations` array instead",
            )),
        ));
    }
    if req.captures.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(
                "vision/annotate does not support multi-output `captures` — \
                 use vision/capture for fan-out",
            )),
        ));
    }
    let resp = do_capture(&state, req, true, inline).await?;
    Ok(Json(ApiResponse::success(VisionCaptureResp::Single(resp))))
}

#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
async fn do_capture(
    state: &Arc<ApiState>,
    req: CaptureRequest,
    require_annotations: bool,
    inline: bool,
) -> Result<CaptureResponse, (StatusCode, Json<ApiResponse<()>>)> {
    if require_annotations
        && req
            .annotations
            .as_ref()
            .map(|a| a.is_empty())
            .unwrap_or(true)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(
                "vision/annotate requires a non-empty annotations array",
            )),
        ));
    }

    let contract = resolve_contract(req.contract.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    let format = pick_format(&contract).expect("contract has at least one format");
    let ext = extension_for(format);

    // Compose cache key from (mutation_id, request shape). Mutation_id bumps
    // on every UI-changing action so cache entries auto-invalidate.
    let force = req.force.unwrap_or(false);
    let cache_key = compose_capture_cache_key(state, &req);

    // Try cache before capturing. Cache hit → skip xcap + pipeline entirely.
    if !force {
        if let Some(hit) = state.vision_cache.get(&cache_key) {
            let bytes = std::fs::read(&hit.path).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("read cached file: {}", e))),
                )
            })?;
            let decoded = image::load_from_memory(&bytes).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("decode cached: {}", e))),
                )
            })?;
            debug!(
                "vision/capture: cache HIT key={} bytes={}",
                &hit.sha256_hex[..12],
                bytes.len()
            );
            let access =
                capture_access(&hit.sha256_hex, &bytes, inline).map_err(|e| e.into_api_error())?;
            return Ok(CaptureResponse {
                url: access.url,
                base64: access.base64,
                sha256: hit.sha256_hex,
                width: decoded.width(),
                height: decoded.height(),
                bytes: bytes.len(),
                format: ext.to_string(),
                contract: contract.name.to_string(),
                // Cache hit: the originating backend is not recorded with the
                // cached image, so backend provenance is unavailable here.
                capture_backend: None,
            });
        }
    }

    let provider = resolve_frame_provider(state, &req.target)
        .await
        .map_err(|e| e.to_json_err())?;
    let frame = provider.frame(state).await.map_err(|e| e.to_json_err())?;

    let capture_backend = capture_backend_label(&frame);

    let crop = resolve_crop_region(state, &req.region, &req.element, frame.width, frame.height)
        .await
        .map_err(|(code, msg)| (code, Json(api_error(msg))))?;

    let annotations: Vec<Annotation> = req
        .annotations
        .unwrap_or_default()
        .into_iter()
        .map(Into::into)
        .collect();
    let redact: Vec<RedactRegion> = req
        .redact
        .unwrap_or_default()
        .into_iter()
        .map(Into::into)
        .collect();

    let pipeline = build_pipeline(contract, crop, annotations, redact);

    let bytes = pipeline.run(frame).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(e.to_string())),
        )
    })?;

    // Decode for final w/h. We already verified the bytes against the contract.
    let decoded = image::load_from_memory(&bytes).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("decode: {}", e))),
        )
    })?;
    let width = decoded.width();
    let height = decoded.height();

    let hit = state
        .vision_cache
        .put(&cache_key, &bytes, ext)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("cache put: {}", e))),
            )
        })?;

    info!(
        "vision/capture: cache MISS key={} contract={} format={} bytes={} {}x{}",
        &hit.sha256_hex[..12],
        contract.name,
        ext,
        bytes.len(),
        width,
        height
    );

    let access = capture_access(&hit.sha256_hex, &bytes, inline).map_err(|e| e.into_api_error())?;
    Ok(CaptureResponse {
        url: access.url,
        base64: access.base64,
        sha256: hit.sha256_hex,
        width,
        height,
        bytes: bytes.len(),
        format: ext.to_string(),
        contract: contract.name.to_string(),
        capture_backend,
    })
}

/// Wire-string label for a frame's source kind, for response echo.
/// `snake_case`, matching the other enums the vision responses carry
/// (`verdict.state`, `snapshotAttribution.state`). Projected rather than
/// derived from `Serialize` so the wire spelling is chosen here and not
/// inherited from a crate type that has no wire consumers of its own.
fn frame_source_kind_label(kind: qontinui_vision_core::FrameSourceKind) -> &'static str {
    // Variants spelled out rather than glob-imported: a glob would bring a
    // variant named `Region` into a module whose `Region` is the geometry
    // struct, and that shadowing is a readability trap (clippy's
    // `enum_glob_use` flags it). The match has no `_` arm on purpose — a
    // variant added upstream is then a BUILD BREAK here rather than a
    // silently mislabelled wire value.
    match kind {
        qontinui_vision_core::FrameSourceKind::Window => "window",
        qontinui_vision_core::FrameSourceKind::Region => "region",
        qontinui_vision_core::FrameSourceKind::Synthetic => "synthetic",
        qontinui_vision_core::FrameSourceKind::Device => "device",
    }
}

/// Wire-string label for a frame's capture backend, for response echo.
/// `Some("Webview2CapturePreview" | "MonitorCrop")` when the frame carries a
/// runner-window backend; `None` for device / synthetic frames.
fn capture_backend_label(frame: &Frame) -> Option<String> {
    frame.source.capture_backend.map(|b| {
        serde_json::to_value(b)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{:?}", b))
    })
}

/// Multi-output capture-once fan-out (plan §3.4). For each [`NamedCapture`]:
/// compose its cache key, check the cache; build the list of misses. If any
/// misses, capture the frame ONCE (one xcap, under one permit) and run each
/// missed pipeline against a clone of the same `Frame`. Hits skip the
/// pipeline entirely. Result: a single xcap feeds N derived outputs with
/// at most one cache-write per miss.
async fn do_multi_capture(
    state: &Arc<ApiState>,
    captures: Vec<NamedCapture>,
    force: bool,
    target: &Option<String>,
    inline: bool,
) -> Result<std::collections::HashMap<String, CaptureResponse>, (StatusCode, Json<ApiResponse<()>>)>
{
    use std::collections::HashMap;
    if captures.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(
                "vision/capture multi-output mode requires a non-empty `captures` array",
            )),
        ));
    }
    // Reject duplicate names — response is keyed by name and silent overwrites
    // are confusing.
    let mut seen = std::collections::HashSet::new();
    for cap in &captures {
        if !seen.insert(cap.name.as_str()) {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(api_error(format!("duplicate capture name: {}", cap.name))),
            ));
        }
    }

    // First pass: resolve contracts + cache keys + look up hits.
    struct Pending {
        name: String,
        req: CaptureRequest,
        contract: OutputContract,
        ext: &'static str,
        cache_key: [u8; 32],
    }
    let mut results: HashMap<String, CaptureResponse> = HashMap::new();
    let mut misses: Vec<Pending> = Vec::new();
    for cap in &captures {
        let mut req = CaptureRequest::from(cap);
        // Propagate the parent request's frame source onto each derived
        // capture so its cache key namespaces by target (NamedCapture has no
        // per-capture target of its own).
        req.target = target.clone();
        let contract = resolve_contract(req.contract.as_deref())
            .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
        let format = pick_format(&contract).expect("contract has at least one format");
        let ext = extension_for(format);
        let cache_key = compose_capture_cache_key(state, &req);

        if !force {
            if let Some(hit) = state.vision_cache.get(&cache_key) {
                let bytes = std::fs::read(&hit.path).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(api_error(format!("read cached: {}", e))),
                    )
                })?;
                let decoded = image::load_from_memory(&bytes).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(api_error(format!("decode cached: {}", e))),
                    )
                })?;
                let access = capture_access(&hit.sha256_hex, &bytes, inline)
                    .map_err(|e| e.into_api_error())?;
                results.insert(
                    cap.name.clone(),
                    CaptureResponse {
                        url: access.url,
                        base64: access.base64,
                        sha256: hit.sha256_hex,
                        width: decoded.width(),
                        height: decoded.height(),
                        bytes: bytes.len(),
                        format: ext.to_string(),
                        contract: contract.name.to_string(),
                        // Cache hit: originating backend not recorded.
                        capture_backend: None,
                    },
                );
                continue;
            }
        }
        misses.push(Pending {
            name: cap.name.clone(),
            req,
            contract,
            ext,
            cache_key,
        });
    }

    // All hits? Skip xcap entirely.
    if misses.is_empty() {
        debug!(
            "vision/capture multi: {} hits, 0 misses → no xcap",
            results.len()
        );
        return Ok(results);
    }

    // Capture frame once (one xcap, one permit) and run each missed pipeline
    // against a clone of the same Frame.
    let provider = resolve_frame_provider(state, target)
        .await
        .map_err(|e| e.to_json_err())?;
    let frame = provider.frame(state).await.map_err(|e| e.to_json_err())?;
    let frame_w = frame.width;
    let frame_h = frame.height;
    let capture_backend = capture_backend_label(&frame);

    let mut runs: Vec<(
        String,
        qontinui_vision_core::Pipeline,
        OutputContract,
        &'static str,
        [u8; 32],
    )> = Vec::with_capacity(misses.len());
    for p in misses {
        let crop = resolve_crop_region(state, &p.req.region, &p.req.element, frame_w, frame_h)
            .await
            .map_err(|(code, msg)| (code, Json(api_error(msg))))?;
        let annotations: Vec<Annotation> = p
            .req
            .annotations
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect();
        let redact: Vec<RedactRegion> = p
            .req
            .redact
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect();
        let pipeline = build_pipeline(p.contract, crop, annotations, redact);
        runs.push((p.name, pipeline, p.contract, p.ext, p.cache_key));
    }

    let pipelines: Vec<(String, qontinui_vision_core::Pipeline)> = runs
        .iter()
        .map(|(name, pipeline, _, _, _)| (name.clone(), pipeline.clone()))
        .collect();

    let multi_results = qontinui_vision_core::multi_run(frame, pipelines);
    let miss_count = runs.len();

    for ((name, _, contract, ext, cache_key), (_name, result)) in
        runs.into_iter().zip(multi_results)
    {
        let bytes = result.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("pipeline '{}': {}", name, e))),
            )
        })?;
        let decoded = image::load_from_memory(&bytes).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("decode '{}': {}", name, e))),
            )
        })?;
        let width = decoded.width();
        let height = decoded.height();
        let hit = state
            .vision_cache
            .put(&cache_key, &bytes, ext)
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!("cache put '{}': {}", name, e))),
                )
            })?;
        let access =
            capture_access(&hit.sha256_hex, &bytes, inline).map_err(|e| e.into_api_error())?;
        results.insert(
            name,
            CaptureResponse {
                url: access.url,
                base64: access.base64,
                sha256: hit.sha256_hex,
                width,
                height,
                bytes: bytes.len(),
                format: ext.to_string(),
                contract: contract.name.to_string(),
                capture_backend: capture_backend.clone(),
            },
        );
    }

    info!(
        "vision/capture multi: {} total outputs, {} cache MISS pipelines on a single xcap",
        results.len(),
        miss_count
    );
    Ok(results)
}

/// `POST /ui-bridge/vision/diff` — capture twice + naive pixel diff.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
async fn vision_diff_handler(
    State(state): State<Arc<ApiState>>,
    UiBridgeJson(req): UiBridgeJson<DiffRequest>,
) -> Result<Json<ApiResponse<DiffResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let mode = req.mode.as_deref().unwrap_or("delta").to_lowercase();
    if !["delta", "overlay", "side_by_side"].contains(&mode.as_str()) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!("unknown diff mode '{}'", mode))),
        ));
    }

    let mut baseline_req: CaptureRequest = req.baseline.into();
    let mut comparison_req: CaptureRequest = req.comparison.into();
    // A single top-level `target` drives both captures. Threading it onto each
    // derived request makes `produce_intermediate_frame` source from the target
    // and namespaces the diff cache key (which Debug-formats both reqs).
    baseline_req.target = req.target.clone();
    comparison_req.target = req.target.clone();

    // We need both raw RGBA buffers to compute a meaningful diff before encoding.
    // Run each spec's crop + alpha-flatten + resize but skip the encoder, then
    // diff in pixel space and re-encode the delta image through the comparison
    // contract.
    let baseline_frame = produce_intermediate_frame(&state, &baseline_req).await?;
    let comparison_frame = produce_intermediate_frame(&state, &comparison_req).await?;

    if baseline_frame.width != comparison_frame.width
        || baseline_frame.height != comparison_frame.height
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!(
                "baseline {}x{} differs from comparison {}x{} — diff requires equal dimensions",
                baseline_frame.width,
                baseline_frame.height,
                comparison_frame.width,
                comparison_frame.height
            ))),
        ));
    }

    let (delta_image, ratio, bbox) = compute_pixel_delta(&baseline_frame, &comparison_frame);
    // Echo the comparison frame's capture backend on the diff envelope.
    let capture_backend = capture_backend_label(&comparison_frame);

    // Persist the delta PNG through a fresh pipeline so we get the standard
    // capture envelope back.
    let contract = resolve_contract(comparison_req.contract.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    let format = pick_format(&contract).expect("contract has at least one format");
    let ext = extension_for(format);

    let delta_frame = Frame::from_rgba(
        delta_image,
        FrameSource {
            kind: qontinui_vision_core::FrameSourceKind::Synthetic,
            scale_factor: comparison_frame.source.scale_factor,
            captured_at: chrono::Utc::now(),
            capture_backend: None,
        },
    );

    let pipeline = build_pipeline(contract, None, Vec::new(), Vec::new());
    let bytes = pipeline.run(delta_frame).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(e.to_string())),
        )
    })?;

    let decoded = image::load_from_memory(&bytes).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("decode: {}", e))),
        )
    })?;

    // Cache the diff under (mutation_id, baseline, comparison, mode).
    let mut_id = state
        .vision_mutation_id
        .load(std::sync::atomic::Ordering::Relaxed);
    let cache_key_input = format!(
        "v=1|diff|mut={mut_id}|mode={mode}|baseline={baseline_req:?}|comparison={comparison_req:?}"
    );
    let cache_key = qontinui_vision_core::sha256_of(cache_key_input.as_bytes());
    let hit = state
        .vision_cache
        .put(&cache_key, &bytes, ext)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("cache put: {}", e))),
            )
        })?;

    let changed_regions = bbox
        .map(|r| {
            vec![RegionRequest {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            }]
        })
        .unwrap_or_default();

    info!(
        "vision/diff: mode={} ratio={:.4} key={} bytes={}",
        mode,
        ratio,
        &hit.sha256_hex[..12],
        bytes.len()
    );

    Ok(Json(ApiResponse::success(DiffResponse {
        capture: CaptureResponse {
            // `vision/diff` has no `inline` field: its capture is fetched by `url`.
            url: super::vision_capture_access::cache_url(&hit.sha256_hex),
            base64: None,
            sha256: hit.sha256_hex,
            width: decoded.width(),
            height: decoded.height(),
            bytes: bytes.len(),
            format: ext.to_string(),
            contract: contract.name.to_string(),
            capture_backend,
        },
        pixel_delta_ratio: ratio,
        changed_regions,
    })))
}

/// Produce an intermediate [`Frame`] reflecting a `CaptureSpec`'s crop + alpha
/// flattening + resize, without encoding. Used by `vision/diff` so we can
/// compare in pixel space.
async fn produce_intermediate_frame(
    state: &Arc<ApiState>,
    req: &CaptureRequest,
) -> Result<Frame, (StatusCode, Json<ApiResponse<()>>)> {
    let contract = resolve_contract(req.contract.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;

    let provider = resolve_frame_provider(state, &req.target)
        .await
        .map_err(|e| e.to_json_err())?;
    let frame = provider.frame(state).await.map_err(|e| e.to_json_err())?;

    let crop = resolve_crop_region(state, &req.region, &req.element, frame.width, frame.height)
        .await
        .map_err(|(code, msg)| (code, Json(api_error(msg))))?;

    // Build a *frame-only* pipeline: stages stop short of encode.
    // We can't actually call Pipeline::run because it must terminate in an
    // Encode. Inline the same steps manually.
    let working = if let Some(r) = crop {
        crop_in_place(frame, r)?
    } else {
        frame
    };
    let working = match contract.alpha_policy {
        AlphaPolicy::Flatten(bg) => flatten_in_place(working, bg),
        AlphaPolicy::Preserve => working,
    };
    let working = if contract.max_long_edge != u32::MAX {
        resize_long_edge(working, contract.max_long_edge)
    } else {
        working
    };
    Ok(working)
}

fn crop_in_place(
    frame: Frame,
    region: Region,
) -> Result<Frame, (StatusCode, Json<ApiResponse<()>>)> {
    // A crop must name a rectangle wholly inside the frame — `fits_in` rejects
    // both an oversized region and a negative origin.
    let Some((cx, cy, cw, ch)) = region
        .fits_in(frame.width, frame.height)
        .then(|| region.clamp_to_frame(frame.width, frame.height))
        .flatten()
    else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(format!(
                "crop region {:?} does not fit in frame {}x{}",
                region, frame.width, frame.height
            ))),
        ));
    };
    // `clamp_to_frame` narrows the (now non-negative, in-bounds) signed origin
    // to the u32 indices `crop_imm` requires.
    let dyn_img = image::DynamicImage::ImageRgba8(frame.buffer);
    let cropped = dyn_img.crop_imm(cx, cy, cw, ch);
    Ok(Frame::from_rgba(cropped.to_rgba8(), frame.source))
}

fn flatten_in_place(frame: Frame, bg: [u8; 3]) -> Frame {
    let mut out = RgbaImage::new(frame.width, frame.height);
    let br = bg[0] as u16;
    let bgc = bg[1] as u16;
    let bb = bg[2] as u16;
    for (x, y, px) in frame.buffer.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let af = a as u16;
        let inv = 255u16 - af;
        let nr = ((r as u16 * af + br * inv) / 255) as u8;
        let ng = ((g as u16 * af + bgc * inv) / 255) as u8;
        let nb = ((b as u16 * af + bb * inv) / 255) as u8;
        out.put_pixel(x, y, image::Rgba([nr, ng, nb, 0xFF]));
    }
    Frame::from_rgba(out, frame.source)
}

fn resize_long_edge(frame: Frame, max: u32) -> Frame {
    let long = frame.width.max(frame.height);
    if long <= max || long == 0 {
        return frame;
    }
    let ratio = max as f64 / long as f64;
    let w = ((frame.width as f64 * ratio).round() as u32).max(1);
    let h = ((frame.height as f64 * ratio).round() as u32).max(1);
    let dyn_img = image::DynamicImage::ImageRgba8(frame.buffer);
    let resized = dyn_img.resize_exact(w, h, image::imageops::FilterType::Lanczos3);
    Frame::from_rgba(resized.to_rgba8(), frame.source)
}

/// Naive single-pass pixel diff. Produces a "delta" RGBA buffer where
/// changed pixels are highlighted red and unchanged pixels copy the
/// comparison frame at 50% brightness. Returns the delta image, the
/// changed-pixel ratio, and a single naive bounding rect of all changed
/// pixels (`None` if nothing changed). Phase 3 will add clustering and the
/// side_by_side / overlay layouts.
fn compute_pixel_delta(a: &Frame, b: &Frame) -> (RgbaImage, f64, Option<Region>) {
    let w = a.width;
    let h = a.height;
    let mut out = RgbaImage::new(w, h);

    let mut changed: u64 = 0;
    let mut total: u64 = 0;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..h {
        for x in 0..w {
            total += 1;
            let pa = a.buffer.get_pixel(x, y).0;
            let pb = b.buffer.get_pixel(x, y).0;
            let diff: u32 = (0..3)
                .map(|c| (pa[c] as i32 - pb[c] as i32).unsigned_abs())
                .sum();
            if diff > 24 {
                changed += 1;
                if x < min_x {
                    min_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if x > max_x {
                    max_x = x;
                }
                if y > max_y {
                    max_y = y;
                }
                out.put_pixel(x, y, image::Rgba([0xFF, 0x33, 0x33, 0xFF]));
            } else {
                let half = [pb[0] / 2, pb[1] / 2, pb[2] / 2, 0xFF];
                out.put_pixel(x, y, image::Rgba(half));
            }
        }
    }

    let ratio = if total == 0 {
        0.0
    } else {
        changed as f64 / total as f64
    };

    let bbox = if changed == 0 {
        None
    } else {
        Some(Region {
            // Buffer indices — always non-negative, so the cast into the
            // signed `Region` origin is lossless.
            x: min_x as i32,
            y: min_y as i32,
            w: max_x.saturating_sub(min_x).saturating_add(1),
            h: max_y.saturating_sub(min_y).saturating_add(1),
        })
    };

    (out, ratio, bbox)
}

/// `POST /ui-bridge/vision/raw` — unsanitized capture. Gated on
/// `QONTINUI_VISION_RAW=1`. When the env is not `"1"`, returns `404` with
/// no body (invisible, not 403, per plan §3.2).
async fn vision_raw_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<RawRequest>>,
) -> Result<Json<ApiResponse<CaptureResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let gate = std::env::var("QONTINUI_VISION_RAW")
        .ok()
        .filter(|v| v == "1");
    if gate.is_none() {
        // Plan: "invisible, not 403". 404 with no body — caller can't tell
        // whether the route exists.
        return Err((StatusCode::NOT_FOUND, Json(api_error(""))));
    }

    let mut req = body.map(|b| b.0).unwrap_or(RawRequest {
        region: None,
        element: None,
        reason: None,
        target: None,
        inline: None,
    });
    // Taken before `req` is Debug-formatted into the cache key below.
    let inline = req.inline.take().unwrap_or(false);
    let reason = req.reason.clone().unwrap_or_default();
    if !matches!(reason.as_str(), "vga_grounding" | "regression_baseline") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error(
                "vision/raw requires `reason` field: \"vga_grounding\" | \"regression_baseline\"",
            )),
        ));
    }

    info!(
        target: "vision_raw_audit",
        reason = %reason,
        element = req.element.as_deref().unwrap_or(""),
        "vision/raw invoked (Phase 2: tracing audit; PG audit table is Phase 3)"
    );

    let provider = resolve_frame_provider(&state, &req.target)
        .await
        .map_err(|e| e.to_json_err())?;
    let frame = provider.frame(&state).await.map_err(|e| e.to_json_err())?;

    let capture_backend = capture_backend_label(&frame);

    let crop = resolve_crop_region(&state, &req.region, &req.element, frame.width, frame.height)
        .await
        .map_err(|(code, msg)| (code, Json(api_error(msg))))?;

    let pipeline = build_raw_pipeline(crop);
    let bytes = pipeline.run(frame).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(e.to_string())),
        )
    })?;

    let decoded = image::load_from_memory(&bytes).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("decode: {}", e))),
        )
    })?;

    // Cache the raw capture under (mutation_id, request, reason). Note: raw
    // bypasses the contract entirely but still benefits from cache reuse for
    // the VGA grounding pipeline (same window state → same bytes).
    let mut_id = state
        .vision_mutation_id
        .load(std::sync::atomic::Ordering::Relaxed);
    let cache_key_input = format!("v=1|raw|mut={mut_id}|reason={reason}|req={req:?}");
    let cache_key = qontinui_vision_core::sha256_of(cache_key_input.as_bytes());
    let hit = state
        .vision_cache
        .put(&cache_key, &bytes, "png")
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("cache put: {}", e))),
            )
        })?;

    let access = capture_access(&hit.sha256_hex, &bytes, inline).map_err(|e| e.into_api_error())?;
    Ok(Json(ApiResponse::success(CaptureResponse {
        url: access.url,
        base64: access.base64,
        sha256: hit.sha256_hex,
        width: decoded.width(),
        height: decoded.height(),
        bytes: bytes.len(),
        format: "png".to_string(),
        contract: "raw".to_string(),
        capture_backend,
    })))
}

// ============================================================================
// Observation envelope for the model-backed routes (extract / describe)
//
// Plan 2026-09-20-ui-bridge-observations-distinguish-cannot-see-from-not-present-and-carry-provenance,
// Phase 2. Both routes used to answer `blocks: []` / `structured` omitted for
// "nothing there", "the model could not be read" and "every block fell under
// the floor" alike, and a model or capture failure as a 500 with prose. Each
// now answers HTTP 200 with an `Observation` whose `status` is `measured`,
// `absent` or `unknown` (with a typed `unknown.code`), decided by the fixed
// rules on `judge_extraction` / `judge_description`. Non-2xx is kept only for
// a malformed request (a region outside the frame, an element id that does
// not resolve, a `target` that resolves to no frame source or cannot be
// captured over its transport) — each with the refusal it already had.
//
// ONE code rule for capture failures, on extract, describe, analyze and
// assert alike (`frame_source_unknown`): an app that could not be reached is
// `app_unreachable`; a capture that was attempted and failed (window gone,
// device capture error, element-rect lookup failure, encode error) is
// `producer_failed`, with a detail that names the capture rather than the
// model.
// ============================================================================

/// Producer id of `POST /ui-bridge/vision/extract` (wire contract).
pub const EXTRACT_PRODUCER_ID: &str = "runner/vision-extract";
/// Producer id of `POST /ui-bridge/vision/describe` (wire contract).
pub const DESCRIBE_PRODUCER_ID: &str = "runner/vision-describe";
/// Producer id of the frame observation `vision/analyze` and `vision/assert`
/// carry: the runner's own frame capture, not any analyzer.
pub const FRAME_PRODUCER_ID: &str = "runner/vision-frame";

/// What the extract/describe cache key is derived from. Named on every
/// answer's `provenance.cache.keyInputs` because it is what tells a reader
/// the key CANNOT see a page that changed on its own: the mutation counter
/// is bumped by control actions and `vision/mutation-occurred`, never by an
/// async load, poll or timer.
pub const MODEL_CACHE_KEY_INPUTS: [&str; 2] = ["mutation_id", "request"];

/// A runner-side producer at THIS crate's version.
fn runner_producer(id: &str) -> Producer {
    Producer::new(id, env!("CARGO_PKG_VERSION"))
}

fn model_cache_provenance(
    hit: bool,
    stored_at: Option<chrono::DateTime<chrono::Utc>>,
) -> CacheProvenance {
    CacheProvenance {
        hit,
        stored_at,
        key_inputs: MODEL_CACHE_KEY_INPUTS
            .iter()
            .map(|k| (*k).to_string())
            .collect(),
    }
}

/// Rewrite an observation's provenance without touching its state.
///
/// `edit` must not change `coverage`: an `absent` is rebuilt through
/// [`Observation::absent`], which re-checks the full-coverage invariant, and
/// a violation degrades to `unknown{producer_failed}` rather than panicking.
fn restamp<T>(obs: Observation<T>, edit: impl FnOnce(&mut Provenance)) -> Observation<T> {
    let (state, mut provenance) = obs.into_parts();
    edit(&mut provenance);
    match state {
        ObservationState::Measured(v) => Observation::measured(v, provenance),
        ObservationState::Absent => {
            let fallback = provenance.clone();
            Observation::absent(provenance).unwrap_or_else(|e| {
                Observation::unknown(
                    UnknownCode::ProducerFailed,
                    format!("internal: provenance edit broke the absent invariant: {e}"),
                    fallback,
                )
            })
        }
        ObservationState::Unknown(u) => Observation::unknown(u.code, u.detail, provenance),
    }
}

/// One cached extract/describe answer, as stored on disk.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedObservation<T> {
    /// When this entry was written.
    stored_at: chrono::DateTime<chrono::Utc>,
    /// When the pixels the answer describes were sampled — carried out of the
    /// cache verbatim, so a hit states the ORIGINAL observation time rather
    /// than the time it was served.
    observed_at: Option<chrono::DateTime<chrono::Utc>>,
    observation: Observation<T>,
}

fn read_cached_observation<T: serde::de::DeserializeOwned>(
    path: &StdPath,
) -> Result<CachedObservation<T>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("decode {}: {e}", path.display()))
}

/// Serve a model-backed observation through the vision cache.
///
/// - Hit (and not `force`): the stored observation, with
///   `cache: {hit: true, storedAt, keyInputs}` and its ORIGINAL `observedAt`.
///   An entry that cannot be read or decoded is treated as a miss.
/// - Miss: `produce` runs; its answer carries `cache: {hit: false,
///   storedAt: null, keyInputs}`. It is stored only when `cacheable` says so.
///   An `unknown` is a failure to look, and caching it would keep answering
///   "could not look" after the cause has gone — and the same holds for a
///   `measured` answer that CONTAINS an unknown (describe's `structured`
///   twin), so each route passes its own predicate ([`answer_is_cacheable`],
///   [`describe_is_cacheable`]).
///
/// `produce` returns `Err` only for a malformed request, which the handler
/// turns into a non-2xx; nothing is cached for it.
async fn serve_cached_observation<T, E, F, Fut>(
    cache: &qontinui_vision_core::VisionCache,
    key: &[u8; 32],
    force: bool,
    route: &str,
    cacheable: fn(&Observation<T>) -> bool,
    produce: F,
) -> Result<Observation<T>, E>
where
    T: Serialize + serde::de::DeserializeOwned + Clone,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Observation<T>, E>>,
{
    if !force {
        if let Some(hit) = cache.get(key) {
            match read_cached_observation::<T>(&hit.path) {
                Ok(entry) => {
                    debug!(
                        "{route}: cache HIT key={} status={:?}",
                        hit.sha256_hex,
                        entry.observation.status()
                    );
                    let stored_at = entry.stored_at;
                    let observed_at = entry.observed_at;
                    return Ok(restamp(entry.observation, |p| {
                        p.observed_at = observed_at;
                        p.cache = Some(model_cache_provenance(true, Some(stored_at)));
                    }));
                }
                Err(e) => warn!("{route}: unreadable cache entry, treating as a miss: {e}"),
            }
        }
    }

    let obs = restamp(produce().await?, |p| {
        p.cache = Some(model_cache_provenance(false, None));
    });
    if cacheable(&obs) {
        let entry = CachedObservation {
            stored_at: chrono::Utc::now(),
            observed_at: obs.provenance().observed_at,
            observation: obs.clone(),
        };
        match serde_json::to_vec(&entry) {
            Ok(bytes) => {
                if let Err(e) = cache.put(key, &bytes, "json") {
                    warn!("{route}: cache put failed: {e} (continuing)");
                }
            }
            Err(e) => warn!("{route}: cache encode failed: {e} (continuing)"),
        }
    }
    Ok(obs)
}

/// Whether an answer may be stored: anything but an `unknown`.
fn answer_is_cacheable<T>(obs: &Observation<T>) -> bool {
    obs.status() != ObservationStatus::Unknown
}

/// Whether a describe answer may be stored: not `unknown`, AND its nested
/// `structured` twin not `unknown` either. A twin the model offered and
/// botched is a failure to look at the structure; caching it would pin
/// `model_reply_unparseable` to this key until the page mutates.
fn describe_is_cacheable(obs: &Observation<DescribeValue>) -> bool {
    answer_is_cacheable(obs)
        && obs
            .value()
            .is_none_or(|v| v.structured.status() != ObservationStatus::Unknown)
}

/// The typed reason for a failed model call. A reply that arrived and could
/// not be parsed is the MODEL's failure; everything else (transport, timeout,
/// a non-2xx from the endpoint) is the producer failing to get an answer.
fn ai_error_code(e: &vision_ai::AiError) -> UnknownCode {
    match e {
        vision_ai::AiError::Parse(_) => UnknownCode::ModelReplyUnparseable,
        vision_ai::AiError::Status(_) | vision_ai::AiError::Http(_) => UnknownCode::ProducerFailed,
    }
}

/// A confidence the model reported, brought into the envelope's `0..=1`
/// contract. Non-finite stays non-finite so `with_confidence` records `null`.
fn model_confidence(c: f64) -> f64 {
    if c.is_finite() {
        c.clamp(0.0, 1.0)
    } else {
        c
    }
}

/// Judge one OCR call into an observation. The rules are all deterministic
/// count comparisons or error-variant matches:
///
/// | model call | raw | kept | belowConfidence | answer |
/// |---|---|---|---|---|
/// | `Err(Parse)` | – | – | – | `unknown{model_reply_unparseable}` |
/// | `Err(Status / Http)` | – | – | – | `unknown{producer_failed}` |
/// | ok | 0 | 0 | 0 | `absent` |
/// | ok | >0 | 0 | 0 | `absent` (every block was whitespace or a duplicate) |
/// | ok | >0 | 0 | >0 | `unknown{below_confidence_floor}` |
/// | ok | >0 | >0 | any | `measured` (degraded when belowConfidence > 0) |
///
/// Coverage counts what the model was asked to read: its raw blocks
/// (`considered = raw`, `measured = raw - belowConfidence`, and a non-zero
/// `belowConfidence` named as unmeasured `text`) — or, when the model
/// returned no block at all, the one image region it read in full
/// (`considered = measured = 1`). So `absent` is never claimed over text the
/// model saw and was not sure of, and never over nothing considered (the
/// envelope refuses `absent` with `considered: 0`).
fn judge_extraction(
    result: Result<vision_ai::OcrExtraction, vision_ai::AiError>,
    model: &str,
    min_confidence: f64,
    observed_at: chrono::DateTime<chrono::Utc>,
    source: Map<String, Value>,
    evaluated_at: chrono::DateTime<chrono::Utc>,
) -> Observation<ExtractValue> {
    let mut source = source;
    source.insert("model".into(), Value::from(model));
    let provenance = |coverage: ObservationCoverage| {
        Provenance::new(runner_producer(EXTRACT_PRODUCER_ID), evaluated_at, coverage)
            .with_observed_at(observed_at)
            .with_source(source.clone())
    };
    let x = match result {
        Ok(x) => x,
        Err(e) => {
            return Observation::unknown(
                ai_error_code(&e),
                format!("OCR call to model `{model}`: {e}"),
                provenance(ObservationCoverage::default()),
            );
        }
    };

    let below = x.dropped.below_confidence;
    let kept = x.blocks.len() as u64;
    let coverage = if x.raw_count == 0 {
        // The model read the whole region and returned no block.
        ObservationCoverage::full(1)
    } else {
        ObservationCoverage {
            considered: x.raw_count,
            measured: x.raw_count.saturating_sub(below),
            unmeasured: if below > 0 {
                vec![UnmeasuredDimension::new(
                    "text",
                    below,
                    UnknownCode::BelowConfidenceFloor,
                )]
            } else {
                Vec::new()
            },
        }
    };

    if kept == 0 && below > 0 {
        return Observation::unknown(
            UnknownCode::BelowConfidenceFloor,
            format!(
                "the model returned {} block(s) and every one carrying text ({below}) scored \
                 under minConfidence {min_confidence:.3}; text may be present — lower \
                 minConfidence or re-capture a sharper region",
                x.raw_count
            ),
            provenance(coverage),
        );
    }
    if kept == 0 {
        let prov = provenance(coverage);
        let fallback = prov.clone();
        return Observation::absent(prov).unwrap_or_else(|e| {
            Observation::unknown(
                UnknownCode::ProducerFailed,
                format!("internal: {e}"),
                fallback,
            )
        });
    }

    // The weakest block the answer rests on, like the assertion DSL's OCR fold.
    let confidence = x
        .blocks
        .iter()
        .map(|b| model_confidence(b.confidence))
        .fold(f64::INFINITY, f64::min);
    Observation::measured(
        ExtractValue {
            blocks: x.blocks,
            aggregate_text: x.aggregate_text,
            dropped: x.dropped,
        },
        provenance(coverage).with_confidence(confidence),
    )
}

/// Run OCR over a captured image and judge the answer. A capture that was
/// attempted and failed is `unknown{producer_failed}` (the detail says it was
/// the capture, not the model) with `observedAt: null`: no sample was taken.
pub(super) async fn run_extract(
    client: &OcrClient,
    captured: Result<CapturedImage, CaptureUnknown>,
    min_confidence: f64,
) -> Observation<ExtractValue> {
    let captured = match captured {
        Ok(c) => c,
        Err(why) => {
            return Observation::unknown(
                why.code,
                why.sentence("read"),
                Provenance::new(
                    runner_producer(EXTRACT_PRODUCER_ID),
                    chrono::Utc::now(),
                    ObservationCoverage::default(),
                ),
            );
        }
    };
    let result = client
        .extract(&captured.png, "image/png", min_confidence)
        .await;
    judge_extraction(
        result,
        client.model(),
        min_confidence,
        captured.observed_at,
        captured.source,
        chrono::Utc::now(),
    )
}

/// Judge one VLM call into an observation.
///
/// - `Err(Parse)` → `unknown{model_reply_unparseable}`; `Err(Status/Http)` →
///   `unknown{producer_failed}`.
/// - An empty caption → `unknown{model_reply_unparseable}`: the prompt asks
///   the model to SAY a region is blank, so an empty reply is not a
///   statement that the region is.
/// - Otherwise `measured`, whose `structured` is its own observation:
///   `measured` (a twin that passed strict validation, confidence = the
///   twin's self-reported one), `absent` (prose-only — no twin offered), or
///   `unknown{model_reply_unparseable}` (a twin offered and refused). The
///   refused case also names `structured` as unmeasured on the outer
///   coverage, so the caption stands degraded.
fn judge_description(
    result: Result<vision_ai::VlmDescription, vision_ai::AiError>,
    model: &str,
    observed_at: chrono::DateTime<chrono::Utc>,
    source: Map<String, Value>,
    evaluated_at: chrono::DateTime<chrono::Utc>,
) -> Observation<DescribeValue> {
    let mut source = source;
    source.insert("model".into(), Value::from(model));
    let tokens = result
        .as_ref()
        .ok()
        .and_then(|d| d.tokens)
        .and_then(|t| serde_json::to_value(t).ok())
        .unwrap_or(Value::Null);
    source.insert("tokens".into(), tokens);
    let provenance = |coverage: ObservationCoverage| {
        Provenance::new(
            runner_producer(DESCRIBE_PRODUCER_ID),
            evaluated_at,
            coverage,
        )
        .with_observed_at(observed_at)
        .with_source(source.clone())
    };
    let d = match result {
        Ok(d) => d,
        Err(e) => {
            return Observation::unknown(
                ai_error_code(&e),
                format!("VLM call to model `{model}`: {e}"),
                provenance(ObservationCoverage::default()),
            );
        }
    };
    if d.description.is_empty() {
        return Observation::unknown(
            UnknownCode::ModelReplyUnparseable,
            format!("model `{model}` returned an empty caption"),
            provenance(ObservationCoverage {
                considered: 1,
                measured: 0,
                unmeasured: vec![UnmeasuredDimension::new(
                    "description",
                    1,
                    UnknownCode::ModelReplyUnparseable,
                )],
            }),
        );
    }

    let mut outer_coverage = ObservationCoverage::full(1);
    let mut outer_confidence = None;
    let structured = match d.structured {
        vision_ai::StructuredTwin::Parsed(summary) => {
            outer_confidence = Some(model_confidence(summary.confidence));
            let prov = provenance(ObservationCoverage::full(1))
                .with_confidence(model_confidence(summary.confidence));
            Observation::measured(summary, prov)
        }
        vision_ai::StructuredTwin::ProseOnly => {
            let prov = provenance(ObservationCoverage::full(1));
            let fallback = prov.clone();
            Observation::absent(prov).unwrap_or_else(|e| {
                Observation::unknown(
                    UnknownCode::ProducerFailed,
                    format!("internal: {e}"),
                    fallback,
                )
            })
        }
        vision_ai::StructuredTwin::Invalid(reason) => {
            let unmeasured =
                UnmeasuredDimension::new("structured", 1, UnknownCode::ModelReplyUnparseable);
            // The image was not measured IN FULL (its twin is missing), so it
            // is counted unmeasured: measured + Σ unmeasured.count == considered.
            outer_coverage = ObservationCoverage {
                considered: 1,
                measured: 0,
                unmeasured: vec![unmeasured.clone()],
            };
            Observation::unknown(
                UnknownCode::ModelReplyUnparseable,
                format!("the structured twin failed strict validation: {reason}"),
                provenance(ObservationCoverage {
                    considered: 1,
                    measured: 0,
                    unmeasured: vec![unmeasured],
                }),
            )
        }
    };

    let mut prov = provenance(outer_coverage);
    if let Some(c) = outer_confidence {
        prov = prov.with_confidence(c);
    }
    Observation::measured(
        DescribeValue {
            description: d.description,
            structured,
        },
        prov,
    )
}

/// Run the VLM over a captured image and judge the answer.
pub(super) async fn run_describe(
    client: &VlmClient,
    captured: Result<CapturedImage, CaptureUnknown>,
    extra_prompt: Option<&str>,
    max_tokens: u32,
) -> Observation<DescribeValue> {
    let captured = match captured {
        Ok(c) => c,
        Err(why) => {
            return Observation::unknown(
                why.code,
                why.sentence("describe"),
                Provenance::new(
                    runner_producer(DESCRIBE_PRODUCER_ID),
                    chrono::Utc::now(),
                    ObservationCoverage::default(),
                ),
            );
        }
    };
    let result = client
        .describe(&captured.png, "image/png", extra_prompt, max_tokens)
        .await;
    judge_description(
        result,
        client.model(),
        captured.observed_at,
        captured.source,
        chrono::Utc::now(),
    )
}

/// A handler's non-2xx answer.
type HandlerError = (StatusCode, Json<ApiResponse<()>>);

/// Capture for a model route, splitting a malformed request (kept non-2xx)
/// from a capture that could not produce pixels (answered as an `unknown`
/// observation — `app_unreachable` or `producer_failed`).
async fn capture_for_model(
    state: &Arc<ApiState>,
    region: &Option<RegionRequest>,
    element: &Option<String>,
    target: &Option<String>,
) -> Result<Result<CapturedImage, CaptureUnknown>, HandlerError> {
    match capture_and_encode_png(state, region, element, target).await {
        Ok(c) => Ok(Ok(c)),
        Err(CaptureFailure::Request(rejection)) => Err(*rejection),
        Err(CaptureFailure::Unknown(why)) => Ok(Err(why)),
    }
}

/// `POST /ui-bridge/vision/extract` (plan §3.2, Phase 4) — capture +
/// PaddleOCR-via-llama-swap → text blocks with bbox, answered as an
/// [`Observation<ExtractValue>`]. **No pixels in the response.** Cache-keyed
/// by (mutation_id, request shape); see [`serve_cached_observation`].
async fn vision_extract_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<ExtractRequest>>,
) -> Result<Json<ApiResponse<Observation<ExtractValue>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let force = req.force.unwrap_or(false);
    let min_conf = req.min_confidence.unwrap_or(0.5).clamp(0.0, 1.0);

    let client = OcrClient::from_env();

    // Cache key: composed pre-capture from request shape + mutation id.
    let mut_id = state
        .vision_mutation_id
        .load(std::sync::atomic::Ordering::Relaxed);
    let cache_input = format!(
        "v=2|extract|mut={mut_id}|model={}|min_conf={:.3}|req={req:?}",
        client.model(),
        min_conf
    );
    let cache_key = qontinui_vision_core::sha256_of(cache_input.as_bytes());

    let obs = serve_cached_observation(
        &state.vision_cache,
        &cache_key,
        force,
        "vision/extract",
        answer_is_cacheable,
        || async {
            let captured =
                capture_for_model(&state, &req.region, &req.element, &req.target).await?;
            Ok::<_, HandlerError>(run_extract(&client, captured, min_conf).await)
        },
    )
    .await?;
    info!(
        "vision/extract: model={} status={:?} cache_hit={}",
        client.model(),
        obs.status(),
        obs.provenance().cache.as_ref().is_some_and(|c| c.hit)
    );
    Ok(Json(ApiResponse::success(obs)))
}

/// `POST /ui-bridge/vision/describe` (plan §3.2, Phase 4) — capture + VLM
/// caption, answered as an [`Observation<DescribeValue>`]. **No pixels in
/// the response.** Cache-keyed by (mutation_id, request shape, max_tokens,
/// prompt).
async fn vision_describe_handler(
    State(state): State<Arc<ApiState>>,
    body: Option<Json<DescribeRequest>>,
) -> Result<Json<ApiResponse<Observation<DescribeValue>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let force = req.force.unwrap_or(false);
    let max_tokens = req.max_tokens.unwrap_or(256).clamp(64, 4096);

    let client = VlmClient::from_env();

    let mut_id = state
        .vision_mutation_id
        .load(std::sync::atomic::Ordering::Relaxed);
    let cache_input = format!(
        "v=2|describe|mut={mut_id}|model={}|tokens={}|req={req:?}",
        client.model(),
        max_tokens
    );
    let cache_key = qontinui_vision_core::sha256_of(cache_input.as_bytes());

    let obs = serve_cached_observation(
        &state.vision_cache,
        &cache_key,
        force,
        "vision/describe",
        describe_is_cacheable,
        || async {
            let captured =
                capture_for_model(&state, &req.region, &req.element, &req.target).await?;
            Ok::<_, HandlerError>(
                run_describe(&client, captured, req.prompt.as_deref(), max_tokens).await,
            )
        },
    )
    .await?;
    info!(
        "vision/describe: model={} status={:?} cache_hit={}",
        client.model(),
        obs.status(),
        obs.provenance().cache.as_ref().is_some_and(|c| c.hit)
    );
    Ok(Json(ApiResponse::success(obs)))
}

/// A PNG ready for a model, with when and from where its pixels were sampled.
#[derive(Debug, Clone)]
pub(super) struct CapturedImage {
    pub png: Vec<u8>,
    /// The frame's own capture time ([`FrameSource::captured_at`]).
    pub observed_at: chrono::DateTime<chrono::Utc>,
    /// [`frame_source_projection`] of the frame the PNG was cut from, plus the
    /// caller's `target` and the crop.
    pub source: Map<String, Value>,
}

/// Why [`capture_and_encode_png`] produced no image.
#[derive(Debug)]
enum CaptureFailure {
    /// The request addressed something that cannot be cut from the frame (a
    /// `target` that resolves to no frame source or cannot be captured over its
    /// transport, a region outside the frame, an element id that does not
    /// resolve). Answered non-2xx, with the route's existing typed refusal:
    /// it is the caller's input that is wrong, not the page.
    /// Boxed: the refusal is ~10x the size of the other variant
    /// (`clippy::large_enum_variant`).
    Request(Box<HandlerError>),
    /// A capture was attempted and could not produce pixels: answered as an
    /// `unknown` observation with this code.
    Unknown(CaptureUnknown),
}

/// Why a model route has no image: the [`UnknownCode`] its observation
/// carries and the detail. A bare `String` converts as `producer_failed` (a
/// capture that was attempted and failed).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CaptureUnknown {
    pub(super) code: UnknownCode,
    pub(super) detail: String,
}

impl From<String> for CaptureUnknown {
    fn from(detail: String) -> Self {
        Self {
            code: UnknownCode::ProducerFailed,
            detail,
        }
    }
}

impl CaptureUnknown {
    /// The observation's unknown detail, naming why there was no image.
    fn sentence(&self, what: &str) -> String {
        match self.code {
            UnknownCode::AppUnreachable => format!(
                "the app could not be reached, so there was no image to {what}: {}",
                self.detail
            ),
            _ => format!(
                "frame capture failed, so there was no image to {what}: {}",
                self.detail
            ),
        }
    }
}

/// Classify a [`FrameSourceError`](super::vision_frame_source::FrameSourceError)
/// for the observation routes, by its variant (never by its text):
///
/// - `UnknownTarget` / `Unsupported` → the request is wrong: the route's
///   existing typed refusal (`400 UNKNOWN_VISION_TARGET`,
///   `422 FRAME_SOURCE_UNSUPPORTED`), unchanged.
/// - `Unreachable` → `app_unreachable`: the app was never reached, so nothing
///   about the page was learned.
/// - `CaptureFailed` / `RunnerCapture` → `producer_failed`: a capture was
///   attempted and failed.
///
/// The detail keeps the source's own `CODE: message`, so the transport code
/// survives inside the observation.
fn frame_source_failure(e: &super::vision_frame_source::FrameSourceError) -> CaptureFailure {
    use super::vision_frame_source::FrameSourceError as E;
    match e {
        E::UnknownTarget(_) | E::Unsupported { .. } => {
            CaptureFailure::Request(Box::new(e.to_json_err()))
        }
        E::Unreachable { .. } | E::CaptureFailed { .. } | E::RunnerCapture(_) => {
            CaptureFailure::Unknown(frame_source_unknown(e))
        }
    }
}

/// The [`CaptureUnknown`] a soft-failed frame capture carries: the typed code
/// for the variant and the source's `CODE: message` as detail. Shared by the
/// model routes and by the frame observation `vision/analyze` and
/// `vision/assert` answer with.
pub(super) fn frame_source_unknown(
    e: &super::vision_frame_source::FrameSourceError,
) -> CaptureUnknown {
    use super::vision_frame_source::FrameSourceError as E;
    let code = match e {
        E::Unreachable { .. } => UnknownCode::AppUnreachable,
        // A target that does not resolve, or cannot be captured over its
        // transport, is not a capture that was attempted: the routes that
        // soft-fail (analyze, assert) carry it as a missing input.
        E::UnknownTarget(_) | E::Unsupported { .. } => UnknownCode::InputMissing,
        E::CaptureFailed { .. } | E::RunnerCapture(_) => UnknownCode::ProducerFailed,
    };
    CaptureUnknown {
        code,
        detail: e.to_frame_error(),
    }
}

/// Classify a [`resolve_crop_region`] refusal for the model routes: a 4xx is
/// the caller's malformed request (kept non-2xx, exactly as before); anything
/// else (the element-rect lookup IPC failing) is a capture step that was
/// attempted and failed.
fn crop_failure(code: StatusCode, msg: String) -> CaptureFailure {
    if code.is_client_error() {
        CaptureFailure::Request(Box::new((code, Json(api_error(msg)))))
    } else {
        CaptureFailure::Unknown(msg.into())
    }
}

/// The frame-source projection every frame-derived observation's
/// `provenance.source` carries: what kind of source produced the frame, which
/// runner-window backend (explicit `null` when none applies), its scale and
/// capture time, and its full size.
fn frame_source_projection(frame: &Frame) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "kind".into(),
        Value::from(frame_source_kind_label(frame.source.kind)),
    );
    m.insert(
        "captureBackend".into(),
        capture_backend_label(frame).map_or(Value::Null, Value::from),
    );
    m.insert(
        "scaleFactor".into(),
        serde_json::json!(frame.source.scale_factor),
    );
    m.insert(
        "capturedAt".into(),
        Value::from(frame.source.captured_at.to_rfc3339()),
    );
    m.insert("width".into(), Value::from(frame.width));
    m.insert("height".into(), Value::from(frame.height));
    m
}

/// Capture the frame, optionally crop to a region or element, and encode as
/// PNG bytes. Shared by `vision/extract` and `vision/describe` — both want
/// the same "raw-ish PNG to feed the model" output.
async fn capture_and_encode_png(
    state: &Arc<ApiState>,
    region_req: &Option<RegionRequest>,
    element_id: &Option<String>,
    target: &Option<String>,
) -> Result<CapturedImage, CaptureFailure> {
    let provider = resolve_frame_provider(state, target)
        .await
        .map_err(|e| frame_source_failure(&e))?;
    let frame = provider
        .frame(state)
        .await
        .map_err(|e| frame_source_failure(&e))?;
    let crop = resolve_crop_region(state, region_req, element_id, frame.width, frame.height)
        .await
        .map_err(|(code, msg)| crop_failure(code, msg))?;
    let observed_at = frame.source.captured_at;
    let mut source = frame_source_projection(&frame);
    // Explicit `null` target = the runner's own window; explicit `null` crop =
    // the whole frame.
    source.insert(
        "target".into(),
        target.clone().map_or(Value::Null, Value::from),
    );
    source.insert(
        "crop".into(),
        crop.map_or(
            Value::Null,
            |r| serde_json::json!({"x": r.x, "y": r.y, "w": r.w, "h": r.h}),
        ),
    );
    // PNG-only pipeline. No alpha policy here — we want lossless bytes to
    // feed the model; the model handles its own preprocessing.
    let mut pipeline = qontinui_vision_core::Pipeline::new();
    if let Some(region) = crop {
        pipeline = pipeline.push(Stage::CropRegion(region));
    }
    pipeline = pipeline.push(Stage::Encode(EncodedFormat::Png));
    let png = pipeline
        .run(frame)
        .map_err(|e| CaptureFailure::Unknown(format!("pipeline: {e}").into()))?;
    Ok(CapturedImage {
        png,
        observed_at,
        source,
    })
}

/// `GET /ui-bridge/vision/cache/{sha256}` — stream a cached image.
async fn vision_cache_get_handler(
    State(state): State<Arc<ApiState>>,
    Path(sha): Path<String>,
) -> Result<Response, (StatusCode, Json<ApiResponse<()>>)> {
    if !sha.chars().all(|c| c.is_ascii_hexdigit()) || sha.len() != 64 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(api_error("invalid sha256 (must be 64 hex chars)")),
        ));
    }
    // Serve from the SAME absolute root the writer (`VisionCache::put`) uses, via
    // the shared cache's own accessor — never a CWD-relative guess (the process
    // CWD is not the runner root, which is what 404'd every GET with "cache empty").
    let dir = state.vision_cache.root();
    if !dir.exists() {
        return Err((StatusCode::NOT_FOUND, Json(api_error("cache empty"))));
    }
    let (path, ext) = find_cache_file(dir, &sha)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("readdir: {}", e))),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("no cache entry for {}", sha))),
            )
        })?;
    let bytes = std::fs::read(&path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("read: {}", e))),
        )
    })?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(mime_for(&ext)),
    );

    debug!(
        "vision/cache GET sha={} ext={} bytes={}",
        sha,
        ext,
        bytes.len()
    );

    Ok((StatusCode::OK, headers, Body::from(bytes)).into_response())
}

/// `POST /ui-bridge/vision/mutation-occurred` — frontend signal that
/// rendered pixels have changed via a path the runner can't observe
/// directly (route change, app-driven re-render, animation settle).
/// Bumps `vision_mutation_id` so the next capture re-renders instead
/// of returning a stale cache entry. Intended caller: the SDK's
/// `window.__UI_BRIDGE__.mutationOccurred()` helper — fire-and-forget;
/// body is ignored.
async fn vision_mutation_occurred_handler(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<MutationOccurredResponse>> {
    bump_mutation_id(&state);
    let mutation_id = state
        .vision_mutation_id
        .load(std::sync::atomic::Ordering::Relaxed);
    Json(ApiResponse::success(MutationOccurredResponse {
        mutation_id,
    }))
}

/// `GET /ui-bridge/vision/health` — pipeline + cache health.
async fn vision_health_handler(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<HealthResponse>> {
    let stats = state.vision_cache.stats();
    let permits = state.vision_capture_semaphore.available_permits() as u32;
    let mutation_id = state
        .vision_mutation_id
        .load(std::sync::atomic::Ordering::Relaxed);
    let vision_capture_preview_count = state
        .vision_capture_preview_count
        .load(std::sync::atomic::Ordering::Relaxed);
    let vision_monitor_crop_count = state
        .vision_monitor_crop_count
        .load(std::sync::atomic::Ordering::Relaxed);
    let (vision_last_fallback_reason, vision_last_fallback_at) = state
        .vision_last_fallback
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|(reason, at)| (Some(reason), Some(at.to_rfc3339())))
        .unwrap_or((None, None));

    Json(ApiResponse::success(HealthResponse {
        pipeline_version: "0.1.1",
        available_slots: permits,
        cache_size_bytes: stats.total_bytes,
        cache_entry_count: stats.entries,
        cache_hits: stats.hits,
        cache_misses: stats.misses,
        cache_evictions: stats.evictions,
        cache_max_bytes: stats.max_bytes,
        mutation_id,
        vision_capture_preview_count,
        vision_monitor_crop_count,
        vision_last_fallback_reason,
        vision_last_fallback_at,
    }))
}

// ============================================================================
// Router + manifest
// ============================================================================

// ============================================================================
// Phase 6: vision/analyze + vision/assert + vision/baseline endpoints
// ============================================================================

/// One baseline as stored in `ApiState.vision_baselines`. Combines the
/// vision-core `BaselineEntry` (element bboxes for layout-shift checks)
/// with provenance.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineRegistryEntry {
    pub name: String,
    /// SHA-256 of the captured PNG at baseline time. Echoed in the
    /// list endpoint so callers can detect mismatches.
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    pub registered_at_unix_ms: i64,
    pub element_bboxes: std::collections::HashMap<String, qontinui_vision_core::Region>,
    /// Which capture this baseline was taken FROM — carried over verbatim
    /// from [`qontinui_vision_core::ElementSnapshot::snapshot_id`] at
    /// baseline time. `None` for a baseline registered from an unattributed
    /// snapshot. See [`qontinui_vision_core::BaselineEntry::snapshot_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
}

/// The element boxes a baseline records: vision-core's own
/// [`qontinui_vision_core::BaselineEntry::from_snapshot`] projection, so the
/// rounding is the one `no_layout_shift_since` compares against.
///
/// `Element::bbox` is the producer's unrounded measurement
/// (`Option<ElementRect>`); the layout-shift check reads each element's
/// `region()` (its pixel-grid rounding). Recording anything else here — an
/// `as i32` / `as u32` truncation in particular — would report up to 1px of
/// phantom shift on every fractional box. Elements with no bbox are skipped,
/// as vision-core skips them, rather than failing the whole baseline.
fn baseline_element_bboxes(
    snapshot: &qontinui_vision_core::ElementSnapshot,
) -> std::collections::HashMap<String, qontinui_vision_core::Region> {
    qontinui_vision_core::BaselineEntry::from_snapshot(snapshot).element_bboxes
}

impl From<&BaselineRegistryEntry> for qontinui_vision_core::BaselineEntry {
    fn from(b: &BaselineRegistryEntry) -> Self {
        qontinui_vision_core::BaselineEntry {
            element_bboxes: b.element_bboxes.clone(),
            snapshot_id: b.snapshot_id.clone(),
        }
    }
}

// ============================================================================
// Frame B — the text-hidden twin (plan 2026-10-13-image-generation-and-visual-
// judgment, Phase 16)
// ============================================================================

/// A caller-supplied frame B: the same page as the frame this call captures,
/// taken with every glyph transparent (the SDK's dev-only
/// `control/text-visibility`). vision-core's `text_over_image_contrast` and the
/// `image` analyzer's per-image `text_contrast` read it; without it they answer
/// `unknown{needs_multi_frame_input}`.
///
/// Exactly one of the two fields: a base64 PNG, or the sha256 of a
/// `vision/cache` PNG entry (what `vision/capture` returns — take it with
/// `contract: "png_strict"`, which neither resizes nor re-encodes lossily).
/// Only a PNG with frame A's exact pixel size is accepted, and it is decoded
/// under limits sized to that frame. A PNG carries no device pixel ratio, so
/// frame B is read at the scale factor of the frame this call captured, as
/// `vision-audit --frame-text-hidden` reads it at `--frame`'s. A base64 frame
/// rides in the request body, which these two routes accept up to
/// [`VISION_FRAME_BODY_LIMIT`] (32 MiB) from the requesters that may send frame
/// B at all; pass a larger one by `sha256`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextHiddenFrameRequest {
    #[serde(default)]
    pub png_base64: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// The request-body ceiling of `vision/analyze` and `vision/assert`, raised
/// from axum's 2 MiB `Json` default so a base64 frame B fits. It applies only
/// to a NonBrowser or FirstParty requester — the only ones that may send frame
/// B ([`refuse_untrusted_frame_b`]); every other one stays at
/// [`UNTRUSTED_VISION_BODY_LIMIT`] ([`limit_untrusted_vision_body`]).
pub(crate) const VISION_FRAME_BODY_LIMIT: usize = 32 * 1024 * 1024;

/// The request-body ceiling of `vision/analyze` and `vision/assert` for any
/// requester but a NonBrowser or FirstParty one: axum's own 2 MiB `Json`
/// default, what these routes accepted before frame B. `vision/analyze` is not
/// a credential door, so a Foreign browser page the origin guard admits can
/// POST it; it gets no more analyzer input than before, and a frame B it may
/// not send is never buffered at 32 MiB to be refused. (`vision/assert` and
/// `vision/component-baseline` are credential doors; the limit stays on them
/// as defence in depth.)
pub(crate) const UNTRUSTED_VISION_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// Hold a requester that is not NonBrowser or FirstParty to
/// [`UNTRUSTED_VISION_BODY_LIMIT`], BEFORE the `UiBridgeJson` extractor
/// buffers and parses the body (it would map an over-limit body to a 400, and
/// only after reading up to the route's [`VISION_FRAME_BODY_LIMIT`]). An absent
/// principal is UNKNOWN, and limited too. A `Content-Length` over the limit is
/// answered 413 without reading the body; any other body — chunked, with no
/// length — is read only until it passes the limit, and then answered 413.
/// What was read is handed on unchanged. A trusted requester passes untouched.
/// Mounted on those two routes, on `POST /ui-bridge/vision/component-baseline`,
/// and on the design compare / fingerprint routes, under their own raised limit
/// (`design::DESIGN_COMPARE_BODY_LIMIT`).
pub(crate) async fn limit_untrusted_vision_body(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use crate::mcp::origin_guard::{OriginClass, RequesterPrincipal};
    use futures::StreamExt;
    let class = request
        .extensions()
        .get::<RequesterPrincipal>()
        .map(|p| p.class);
    if matches!(
        class,
        Some(OriginClass::NonBrowser | OriginClass::FirstParty)
    ) {
        return next.run(request).await;
    }
    let too_large = || {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(ApiResponse::<()>::error_with_code(
                format!(
                    "Request body exceeds {UNTRUSTED_VISION_BODY_LIMIT} bytes, the limit for this \
                     requester (requester class: {}); only a non-browser caller or the \
                     runner's own UI may send a larger one to this route",
                    class.map(OriginClass::as_str).unwrap_or("unknown")
                ),
                "PAYLOAD_TOO_LARGE",
            )),
        )
            .into_response()
    };
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > UNTRUSTED_VISION_BODY_LIMIT as u64) {
        return too_large();
    }
    let (parts, body) = request.into_parts();
    let mut stream = body.into_data_stream();
    let mut read = bytes::BytesMut::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) if read.len() + chunk.len() > UNTRUSTED_VISION_BODY_LIMIT => {
                return too_large()
            }
            Ok(chunk) => read.extend_from_slice(&chunk),
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse::<()>::error_with_code(
                        format!("Failed to read the request body: {e}"),
                        "BAD_REQUEST",
                    )),
                )
                    .into_response()
            }
        }
    }
    next.run(axum::extract::Request::from_parts(
        parts,
        Body::from(read.freeze()),
    ))
    .await
}

/// The decode ceiling for a supplied frame B: its pixels as RGBA, with room
/// for the decoder's own buffers. Frame A's size bounds it first.
const TEXT_HIDDEN_FRAME_MAX_ALLOC: u64 = 512 * 1024 * 1024;

/// Refuse a frame-B request that cannot be honoured, before anything is
/// captured or hidden. `reads_frame_b` says whether the analysis asked for
/// reads frame B at all (the `image` analyzer, or a `text_over_image_contrast`
/// assertion): hiding the runner's text for a frame nothing reads alters the
/// page for nothing, so `captureTextHidden` is refused without one. The same
/// goes for a request with no `snapshot` (`has_snapshot`): both readers find
/// the text elements in the snapshot, so without one vision-core can only
/// answer unknown, and the hide would alter the page for nothing.
fn check_text_hidden_request(
    supplied: Option<&TextHiddenFrameRequest>,
    ids: Option<&[String]>,
    capture: bool,
    target: Option<&str>,
    reads_frame_b: bool,
    has_snapshot: bool,
) -> Result<(), String> {
    if ids.is_some() && supplied.is_none() {
        return Err(if capture {
            "textHiddenIds goes with a supplied textHiddenFrame; under captureTextHidden the \
             runner reports which elements its own hide covered"
                .into()
        } else {
            "textHiddenIds names the elements hidden in textHiddenFrame, and no \
             textHiddenFrame was supplied"
                .into()
        });
    }
    if capture && supplied.is_some() {
        return Err(
            "textHiddenFrame and captureTextHidden are exclusive: frame B is either \
             supplied or captured here, not both"
                .into(),
        );
    }
    if capture {
        if let Some(target) = target {
            return Err(format!(
                "captureTextHidden hides text in the runner's OWN webview only, and this call \
                 targets '{target}'; capture frame B there (inject-cli for a web page) and \
                 pass it as textHiddenFrame"
            ));
        }
        if !reads_frame_b {
            return Err(
                "captureTextHidden hides the page's text for frame B, and nothing in this \
                 request reads frame B: use the `image` analyzer or a \
                 `text_over_image_contrast` assertion"
                    .into(),
            );
        }
        if !has_snapshot {
            return Err(
                "captureTextHidden needs a `snapshot`: frame B is read only where the \
                 snapshot places text, so without one every text-over-image check answers \
                 unknown and the hide would alter the page for nothing"
                    .into(),
            );
        }
    }
    if supplied.is_some() && !reads_frame_b {
        return Err(
            "textHiddenFrame is frame B, and nothing in this request reads frame B: use the \
             `image` analyzer or a `text_over_image_contrast` assertion"
                .into(),
        );
    }
    if let Some(f) = supplied {
        match (&f.png_base64, &f.sha256) {
            (Some(_), Some(_)) | (None, None) => {
                return Err("textHiddenFrame takes exactly one of pngBase64 or sha256".into())
            }
            (None, Some(sha)) if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) => {
                return Err("textHiddenFrame.sha256 must be 64 hex chars".into())
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refuse frame B to a caller that may not drive it: `captureTextHidden` alters
/// the runner's own page (the direct `control/text-visibility` route is a
/// credential door, and `captureTextHidden` must not be a way around it), and a
/// supplied `textHiddenFrame` makes the runner read a vision-cache file or
/// decode a caller's image. Only a NonBrowser or FirstParty requester may ask
/// for either — the origin guard's own classification
/// ([`RequesterPrincipal`]); an absent principal is UNKNOWN and refused.
/// Answered with 403, before anything is captured, hidden or decoded.
fn refuse_untrusted_frame_b(
    principal: Option<&crate::mcp::origin_guard::RequesterPrincipal>,
    supplied: bool,
    capture: bool,
) -> Result<(), String> {
    use crate::mcp::origin_guard::OriginClass;
    if !supplied && !capture {
        return Ok(());
    }
    match principal.map(|p| p.class) {
        Some(OriginClass::NonBrowser | OriginClass::FirstParty) => Ok(()),
        class => Err(format!(
            "{} is reachable only from a non-browser caller or the runner's own UI \
             (requester class: {})",
            if capture {
                "captureTextHidden hides the runner's text and"
            } else {
                "textHiddenFrame reads the vision cache or decodes a caller image and"
            },
            class.map(OriginClass::as_str).unwrap_or("unknown")
        )),
    }
}

/// Decode a caller-supplied frame B: a PNG of exactly `expected` (frame A's
/// width and height) pixels, read at `scale_factor` (frame A's). The header is
/// read first and anything else refused before a pixel is decoded; the decode
/// runs under [`image::Limits`] sized to frame A. `cache_root` is the
/// `vision/cache` root a `sha256` is looked up under. Blocking: call it from
/// the blocking pool.
fn decode_text_hidden_frame(
    supplied: &TextHiddenFrameRequest,
    scale_factor: f64,
    expected: (u32, u32),
    cache_root: &StdPath,
) -> Result<Frame, String> {
    use base64::Engine as _;
    use std::io::Cursor;
    let bytes = match (&supplied.png_base64, &supplied.sha256) {
        (Some(b64), None) => base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("textHiddenFrame.pngBase64 is not base64: {e}"))?,
        (None, Some(sha)) => {
            // Cache entries are named by the lowercase hex digest.
            let sha = sha.to_ascii_lowercase();
            let (path, ext) = find_cache_file(cache_root, &sha)
                .map_err(|e| format!("textHiddenFrame.sha256: vision cache unreadable: {e}"))?
                .ok_or_else(|| {
                    format!("textHiddenFrame.sha256: no vision cache entry for {sha}")
                })?;
            if !ext.eq_ignore_ascii_case("png") {
                return Err(format!(
                    "textHiddenFrame.sha256: the vision cache entry for {sha} is .{ext}, not a \
                     PNG; capture frame B with contract \"png_strict\""
                ));
            }
            std::fs::read(&path)
                .map_err(|e| format!("textHiddenFrame.sha256: read {}: {e}", path.display()))?
        }
        _ => return Err("textHiddenFrame takes exactly one of pngBase64 or sha256".into()),
    };
    let header = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| format!("textHiddenFrame: unreadable header: {e}"))?;
    if header.format() != Some(image::ImageFormat::Png) {
        return Err(format!(
            "textHiddenFrame must be a PNG (got {})",
            header.format().map_or_else(
                || "an unrecognised format".to_string(),
                |f| format!("{f:?}")
            )
        ));
    }
    let dims = header
        .into_dimensions()
        .map_err(|e| format!("textHiddenFrame: unreadable PNG header: {e}"))?;
    if dims != expected {
        return Err(format!(
            "textHiddenFrame is {}x{} px and the frame is {}x{} px: frame B must be the same \
             page captured at the same size",
            dims.0, dims.1, expected.0, expected.1
        ));
    }
    let rgba = decode_png_limited(
        &bytes,
        text_hidden_frame_limits(expected, TEXT_HIDDEN_FRAME_MAX_ALLOC),
    )?;
    Ok(Frame::from_rgba(
        rgba,
        FrameSource {
            // Not captured by this runner: the caller made it.
            kind: qontinui_vision_core::FrameSourceKind::Synthetic,
            scale_factor,
            captured_at: chrono::Utc::now(),
            capture_backend: None,
        },
    ))
}

/// The decode limits for a supplied frame B: frame A's own dimensions, and an
/// allocation ceiling.
fn text_hidden_frame_limits(expected: (u32, u32), max_alloc: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(expected.0);
    limits.max_image_height = Some(expected.1);
    limits.max_alloc = Some(max_alloc);
    limits
}

/// Decode PNG `bytes` under `limits`: the decoder refuses, rather than
/// allocates, past them.
fn decode_png_limited(bytes: &[u8], limits: image::Limits) -> Result<RgbaImage, String> {
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    reader.limits(limits);
    Ok(reader
        .decode()
        .map_err(|e| format!("textHiddenFrame is not a decodable PNG: {e}"))?
        .to_rgba8())
}

/// Run blocking `work` — a file read, an image decode — on the blocking pool,
/// off the tokio worker.
async fn off_worker<T, W>(work: W) -> Result<T, String>
where
    T: Send + 'static,
    W: FnOnce() -> Result<T, String> + Send + 'static,
{
    spawn_blocking_tracked(work)
        .await
        .unwrap_or_else(|e| Err(format!("blocking task: {e}")))
}

/// Frame B for one `vision/analyze` or `vision/assert` call, and what the
/// response reports about it.
#[derive(Debug, Default)]
struct TextHidden {
    frame: Option<Frame>,
    /// The ids of the text elements reported hidden in `frame`: the caller's
    /// `textHiddenIds` with a supplied frame. `None` on the runner arm: the
    /// SDK's hide reports coverage counts, not ids (ui-bridge#265), so
    /// vision-core infers the hide from the pixels there.
    ids: Option<Vec<String>>,
    /// Why there is no frame B although one was asked for.
    error: Option<String>,
    /// The runner arm's hide/restore record (`captureTextHidden` only).
    run: Option<super::text_visibility::TextVisibilityRun>,
}

/// Frame A and, when the request asked for one, frame B: the runner arm under
/// `captureTextHidden`, else frame A from `target` and a supplied frame B.
/// Frame A is best-effort (see the handlers); its error is returned beside it.
async fn capture_frames(
    state: &Arc<ApiState>,
    target: &Option<String>,
    supplied: Option<&TextHiddenFrameRequest>,
    ids: Option<Vec<String>>,
    capture: bool,
) -> (Option<Frame>, Option<CaptureUnknown>, TextHidden) {
    if capture {
        return capture_text_hidden_arm(state).await;
    }
    let frame_result = match resolve_frame_provider(state, target).await {
        Ok(provider) => provider.frame(state).await,
        Err(e) => Err(e),
    }
    // Soft-fail, but keep the typed code: an `UnknownCode` for the frame
    // observation, and the source's `CODE: message` as its detail.
    .map_err(|e| frame_source_unknown(&e));
    let (frame, frame_error) = match frame_result {
        Ok(f) => (Some(f), None),
        Err(e) => {
            warn!(
                "vision: frame capture failed ({}), continuing snapshot-only: {}",
                e.code, e.detail
            );
            (None, Some(e))
        }
    };
    let Some(supplied) = supplied else {
        return (frame, frame_error, TextHidden::default());
    };
    let Some(frame_a) = frame.as_ref() else {
        let error = format!(
            "frame B is the text-hidden twin of the frame, and no frame was captured ({})",
            frame_error
                .as_ref()
                .map_or("no reason given", |e| e.detail.as_str())
        );
        return (
            frame,
            frame_error,
            TextHidden {
                error: Some(error),
                ..Default::default()
            },
        );
    };
    let supplied = supplied.clone();
    let scale = frame_a.source.scale_factor;
    let expected = (frame_a.width, frame_a.height);
    let cache_root = state.vision_cache.root().to_path_buf();
    // The file read and the decode are blocking work: off the tokio worker.
    let decoded =
        off_worker(move || decode_text_hidden_frame(&supplied, scale, expected, &cache_root)).await;
    let text_hidden = match decoded {
        Ok(f) => TextHidden {
            frame: Some(f),
            ids,
            ..Default::default()
        },
        Err(e) => TextHidden {
            error: Some(e),
            ..Default::default()
        },
    };
    (frame, frame_error, text_hidden)
}

/// Frame B must come from the backend that took frame A: the WebView2
/// `CapturePreview` path and the monitor crop composite differently, so their
/// pixels differ where no glyph is, and the difference would read as glyphs.
fn pair_backends_agree(a: &Frame, b: &Frame) -> Result<(), String> {
    if a.source.capture_backend == b.source.capture_backend {
        return Ok(());
    }
    Err(format!(
        "frame B discarded: frame A was captured by {} and frame B by {}; two backends \
         composite differently, so their difference is not the glyphs",
        capture_backend_label(a).unwrap_or_else(|| "no runner-window backend".into()),
        capture_backend_label(b).unwrap_or_else(|| "no runner-window backend".into()),
    ))
}

/// The size of `state.vision_capture_semaphore`: concurrent runner-window
/// captures. The `captureTextHidden` arm takes ALL of them.
pub(crate) const VISION_CAPTURE_PERMITS: u32 = 2;

/// The runner arm (`captureTextHidden`): frame A and frame B of the runner's
/// own window around a hide of its webview's text, under one lock and EVERY
/// capture permit ([`super::text_visibility::capture_text_hidden_pair`]), so no
/// other VISION capture (each takes a permit in [`capture_runner_window`])
/// lands while the text is hidden. Captures that take no permit are not held
/// off and can see the hidden page: `screenshots::capture_runner_window_base64`
/// (called from `elements.rs`, `errors.rs` and `mcp_api.rs`), exploration's
/// and streaming's window grabs, and a monitor capture. A DOM read (snapshot,
/// discover) during the hide is not covered either.
///
/// The lock and the permits are held until the restore has answered; when it
/// FAILED (the webview unreachable, say), until the arm's TTL
/// ([`super::text_visibility::CAPTURE_TTL_MS`]) has restored the page. On a
/// cancel they go with the guard's spawned restore
/// ([`super::text_visibility::restore_after_cancel`]), which runs the same
/// retry and the same TTL hold — counted from the hide's reply, or from the
/// cancel when it came before the reply — and releases them only after its
/// bump; if THAT restore is not verified, it is logged, and the TTL-restore
/// bumps retire any capture cached before the TTL restore.
async fn capture_text_hidden_arm(
    state: &Arc<ApiState>,
) -> (Option<Frame>, Option<CaptureUnknown>, TextHidden) {
    use super::text_visibility::{
        capture_text_hidden_pair, restore_after_cancel, schedule_mutation_bump, HideTimes,
        PairLockGuard,
    };
    let send = |kind: &'static str, body: serde_json::Value| {
        let state = Arc::clone(state);
        async move { super::request::ui_bridge_request_sync(&state, kind, body).await }
    };
    let acquire = || async {
        Arc::clone(&state.vision_capture_semaphore)
            .acquire_many_owned(VISION_CAPTURE_PERMITS)
            .await
            .map_err(|e| format!("capture semaphore acquire: {e}"))
    };
    let abort_state = Arc::clone(state);
    // Spawned holding the arm's lock AND its permits: `restore_after_cancel`
    // runs the main path's own retry and TTL hold, bumps, and only then
    // releases them — so no other arm starts, and no other vision capture sees
    // the text-hidden page, until the page is known restored or the TTL has
    // had time to restore it.
    let abort_restore =
        move |lock: PairLockGuard, permits: tokio::sync::OwnedSemaphorePermit, times: HideTimes| {
            let (send_state, bump_state) = (Arc::clone(&abort_state), Arc::clone(&abort_state));
            let restore = restore_after_cancel(
                move |kind: &'static str, body: serde_json::Value| {
                    let state = Arc::clone(&send_state);
                    async move { super::request::ui_bridge_request_sync(&state, kind, body).await }
                },
                move || bump_mutation_id(&bump_state),
                move |delay_ms| schedule_mutation_bump(&abort_state, delay_ms),
                lock,
                permits,
                times,
            );
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    runtime.spawn(restore);
                }
                // No runtime to restore on (a shutdown): the arm's TTL restores the
                // page instead.
                Err(e) => warn!(
                    "vision: no tokio runtime to restore the webview's text on ({e}); the \
                 {} ms TTL will restore it",
                    super::text_visibility::CAPTURE_TTL_MS
                ),
            }
        };
    let out = capture_text_hidden_pair(
        send,
        acquire,
        || capture_runner_window_frame_permitted(state),
        || bump_mutation_id(state),
        |delay_ms| schedule_mutation_bump(state, delay_ms),
        abort_restore,
    )
    .await;
    text_hidden_from_pair(out)
}

/// The runner arm's outcome as the handlers consume it: frame A (or why not),
/// and frame B with its record — frame B dropped, with the reason, when it
/// does not pair with frame A ([`pair_backends_agree`]).
fn text_hidden_from_pair(
    out: super::text_visibility::TextHiddenPair<Frame>,
) -> (Option<Frame>, Option<CaptureUnknown>, TextHidden) {
    let (frame, frame_error) = match out.frame_a {
        Ok(f) => (Some(f), None),
        Err(e) => (None, Some(CaptureUnknown::from(e))),
    };
    let (frame_b, error) = match (out.frame_b, frame.as_ref()) {
        (Ok(b), Some(a)) => match pair_backends_agree(a, &b) {
            Ok(()) => (Some(b), None),
            Err(e) => (None, Some(e)),
        },
        (Ok(_), None) => (None, Some("frame B without a frame A".into())),
        (Err(e), _) => (None, Some(e)),
    };
    (
        frame,
        frame_error,
        TextHidden {
            frame: frame_b,
            // Follow-up: fill from the hide's report once the SDK reports the
            // ids it hid; ui-bridge#265's hide reports counts only.
            ids: None,
            error,
            run: out.run,
        },
    )
}

/// Run `analyzer` over frame A, its text-hidden twin and the snapshot. The one
/// place the handler builds `AnalyzeInput`, so a test entering here observes
/// what reaches vision-core.
fn run_analyzer(
    analyzer: qontinui_vision_core::Analyzer,
    frame: Option<&Frame>,
    text_hidden_frame: Option<&Frame>,
    text_hidden_ids: Option<&[String]>,
    snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
) -> qontinui_vision_core::AnalyzerResult {
    let input = qontinui_vision_core::AnalyzeInput {
        frame,
        snapshot,
        prior_frame: None, // future: look up by sha256 in cache
        text_hidden_frame,
        text_hidden_ids,
    };
    qontinui_vision_core::analyzers::run(analyzer, &input)
}

/// Evaluate `assertions` over frame A, its text-hidden twin, the snapshot, the
/// OCR blocks, the baselines and the `timelineRef` timeline. The one place the
/// handler builds `EvalContext`, so a test entering here observes what reaches
/// vision-core.
#[expect(
    clippy::too_many_arguments,
    reason = "one argument per EvalContext field the runner fills (the literal below names every field), listed so a field vision-core adds fails the build here"
)]
fn evaluate_assertions(
    assertions: &[qontinui_vision_core::Assertion],
    snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
    frame: Option<&Frame>,
    text_hidden_frame: Option<&Frame>,
    text_hidden_ids: Option<&[String]>,
    ocr_blocks: Option<&[qontinui_vision_core::OcrBlockRef<'_>]>,
    baselines: Option<&std::collections::HashMap<String, qontinui_vision_core::BaselineEntry>>,
    timeline: Option<&qontinui_vision_core::ChangeTimeline>,
    component_baselines: Option<
        &std::collections::HashMap<String, qontinui_vision_core::ComponentBaseline>,
    >,
    component_captures: Option<
        &std::collections::HashMap<String, qontinui_vision_core::ComponentCapture>,
    >,
) -> Vec<qontinui_vision_core::AssertionResult> {
    let ctx = qontinui_vision_core::EvalContext {
        snapshot,
        frame,
        text_hidden_frame,
        text_hidden_ids,
        ocr_blocks,
        baselines,
        timeline,
        component_baselines,
        component_captures,
    };
    assertions
        .iter()
        .map(|a| qontinui_vision_core::evaluate_assertion(a, &ctx))
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeRequest {
    pub analyzer: qontinui_vision_core::Analyzer,
    /// Snapshot supplied by the caller. The runner does not auto-fetch
    /// from `discover` — callers (skills, tests) bring their own
    /// snapshot for deterministic input. A future revision can add an
    /// `auto_snapshot: true` flag that triggers a runner-side discover.
    #[serde(default)]
    pub snapshot: Option<qontinui_vision_core::ElementSnapshot>,
    /// Optional: name of a registered baseline to use as a prior frame
    /// for the `dynamic` analyzer.
    #[serde(default)]
    pub prior_frame_sha256: Option<String>,
    /// Optional: capture region. If `None`, captures the full window.
    #[serde(default)]
    pub region: Option<RegionRequest>,
    #[serde(default)]
    pub element: Option<String>,
    /// Optional vision target. `None` analyzes the runner's own desktop
    /// window; a device/app id sources the frame from that target instead —
    /// see [`super::vision_frame_source`].
    #[serde(default)]
    pub target: Option<String>,
    /// Optional: frame B, the text-hidden twin of the frame this call
    /// captures, supplied by the caller. See [`TextHiddenFrameRequest`].
    #[serde(default)]
    pub text_hidden_frame: Option<TextHiddenFrameRequest>,
    /// Optional, only with `textHiddenFrame`: the ids of the text elements
    /// the producer reports it hid in that frame. Supplied, a text element
    /// not in it is unmeasured ("not reported hidden"); absent, the hide is
    /// inferred from the pixels. Passed to vision-core as `text_hidden_ids`.
    #[serde(default)]
    pub text_hidden_ids: Option<Vec<String>>,
    /// Optional: take frame B HERE — the runner arm of plan Phase 16 step 2.
    /// The runner captures the frame as usual, hides every glyph in its OWN
    /// webview (`control/text-visibility`), captures frame B, and restores the
    /// page, all inside this request; the response's `textVisibility` says
    /// what the page answered and whether it ended restored. Only for the
    /// runner's own window (`target` absent), exclusive with
    /// `textHiddenFrame`, and only when something in the request reads frame
    /// B and a `snapshot` places the text it is read at. The hide is a dev
    /// control: it works only where the webview opted
    /// into dev controls (a Vite dev runner, after qontinui-runner#2311), and
    /// everywhere else — every exe-mode runner — answers
    /// `capability_unavailable_in_build`, reported in `textHiddenFrameError`.
    #[serde(default)]
    pub capture_text_hidden: bool,
}

impl RequestHints for AnalyzeRequest {
    fn shape_error_suggestions() -> Option<Vec<String>> {
        Some(vec![
            "Required field: `analyzer` (one of: \"layout\", \"typography\", \"color\", \
             \"dynamic\", \"elements\", \"image\"). \
             Optional: `snapshot` (ElementSnapshot), `region`, `element`, `target`, \
             `textHiddenFrame` ({pngBase64} or {sha256}: frame B, text hidden, a PNG of the \
             frame's size; bodies up to 32 MiB, from a non-browser caller or the runner's own \
             UI only — 2 MiB from any other) with an optional `textHiddenIds`, or \
             `captureTextHidden: true` (the runner hides its own webview's text for frame B; \
             only with the `image` analyzer and a `snapshot`)."
                .to_string(),
            "Use `vision/assert` for targeted pass/fail checks; \
             use `vision/analyze` for broad findings across a frame."
                .to_string(),
        ])
    }
    fn shape_error_data() -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "allowedAnalyzers": ["layout", "typography", "color", "dynamic", "elements", "image"]
        }))
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeResponse {
    pub analyzer: qontinui_vision_core::Analyzer,
    /// Where this answer came from, in the Observation envelope's provenance
    /// shape (every key always present). `producer` is
    /// `vision-core/<analyzer>` at the linked vision-core version;
    /// `coverage` restates the verdict (`considered: 1`; `checked` is
    /// `measured: 1`, while `degraded` and `blocked` are `measured: 0` and
    /// name the analyzer as the unmeasured dimension with the verdict's code,
    /// so `measured + Σ unmeasured.count == considered` always holds);
    /// `observedAt` is the frame's capture time for the pixel analyzers
    /// (color, dynamic, image) and `null` for the snapshot-only ones, whose
    /// snapshot carries no time; `confidence` is the weakest finding
    /// confidence, `null` when every finding was deduced; `cache` is `null`
    /// (no cache); `source` is the `snapshotAttribution` object. The verdict
    /// itself stays in `verdict`.
    pub provenance: Provenance,
    pub findings: Vec<qontinui_vision_core::Finding>,
    /// The analyzer's own verdict on whether its preconditions were met.
    ///
    /// **Read this before `findings`.** An empty `findings` list is not
    /// self-describing: under `{"state":"checked"}` it means the page is
    /// clean, while under `{"state":"blocked"}` it means the snapshot was
    /// too impoverished to check anything and the list answers nothing.
    /// Those two used to be byte-identical on the wire, which is the defect
    /// this field closes — a snapshot whose elements carry no geometry made
    /// `layout` return `[]`, indistinguishable from a genuine pass.
    pub verdict: qontinui_vision_core::AnalyzerVerdict,
    /// What the analyzer actually had to work with, computed from the
    /// snapshot itself rather than from any producer's claim.
    ///
    /// **`None` here has TWO causes and they are different facts.** Either
    /// the analyzer takes no snapshot at all (`dynamic` never sets it, even
    /// when the caller supplied one), or no snapshot was supplied.
    /// `snapshotAttribution.state` is the disambiguator: `absent` means the
    /// caller sent none, anything else means the analyzer declined to count
    /// one it was given. Read the two together — neither alone answers the
    /// question, and this field on its own was the collapsed reading before
    /// `snapshotAttribution` existed.
    ///
    /// Note also that this presence rule is NOT the assert path's: there,
    /// `coverage` is present exactly when a snapshot was supplied, because
    /// the assert handler counts unconditionally. Same function, different
    /// presence rule.
    ///
    /// Note `withStacking` counts POPULATED stacking ranks and asserts
    /// nothing about whether the producer resolved them correctly, so a high
    /// value is not by itself a trust signal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<qontinui_vision_core::SnapshotCoverage>,
    /// The frame this call captured, as ONE observation with three states.
    /// It replaced an optional frame plus a separate error-string key — two
    /// keys that could disagree, and an omitted frame read the same as an
    /// older build. `measured` carries the frame's provenance
    /// (`provenance.observedAt` = its capture time); `unknown` carries why
    /// there were no pixels (`app_unreachable`, `producer_failed`, or
    /// `input_missing` for a `target` that cannot supply a frame), with the
    /// frame source's `CODE: message` as `unknown.detail`. The snapshot-only
    /// analyzers (layout, typography, elements) ran either way.
    pub frame: Observation<AnalyzedFrameInfo>,
    /// When this analyzer finished, on the runner's clock. Stamped the
    /// instant [`qontinui_vision_core::analyzers::run`] returns.
    ///
    /// Distinct from `frame.capturedAt`, and it is the only time that
    /// describes the OBSERVATION. `capturedAt` is present on essentially
    /// every response — the handler captures a frame best-effort whichever
    /// analyzer was asked for — but on the three snapshot-only analyzers
    /// (layout, typography, elements) it dates a frame that did not
    /// participate in the analysis at all. Present is not the same as
    /// relevant, and only this field is both.
    ///
    /// Never absent, and deliberately so — including under a
    /// [`qontinui_vision_core::AnalyzerVerdict::Blocked`] verdict. A refusal
    /// to answer is still an observation, and it is still an observation
    /// made at a particular moment; dropping the time there would make the
    /// one response a reader most needs to age the least ageable.
    pub evaluated_at: chrono::DateTime<chrono::Utc>,
    /// Identity of the snapshot this analysis consumed. See
    /// [`SnapshotAttribution`] for why this is three states rather than an
    /// `Option<String>`.
    ///
    /// Named `snapshotAttribution` rather than `snapshot` so it cannot be
    /// confused with the REQUEST's `snapshot` field, which is an
    /// `ElementSnapshot` and a completely different shape.
    pub snapshot_attribution: SnapshotAttribution,
    /// The per-image and page-level VALUES the `image` analyzer measured,
    /// each an `Observation` with its own provenance — forwarded verbatim
    /// from [`qontinui_vision_core::AnalyzerResult::image_values`].
    ///
    /// The image analyzer's output IS these values: its findings are `Info`
    /// only, so a projection that dropped this field would return a
    /// verdict and an empty-looking finding list while the measurements
    /// were computed and thrown away. Omitted (never `null`) for every
    /// other analyzer and for an `image` run that was `Blocked` (no frame,
    /// so nothing was read).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_values: Option<qontinui_vision_core::analyzers::image::ImageValues>,
    /// Provenance of frame B (`textHiddenFrame` supplied, or taken under
    /// `captureTextHidden`), when there is one. Only the `image` analyzer
    /// reads it, for each image's `textContrast`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_hidden_frame: Option<AnalyzedFrameInfo>,
    /// Why there is no frame B although the request asked for one. Without
    /// it `textContrast` is `unknown{needs_multi_frame_input}`; this says why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_hidden_frame_error: Option<String>,
    /// `captureTextHidden` only: what the runner's webview answered to the
    /// hide and the restore, and whether the page ended restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_visibility: Option<super::text_visibility::TextVisibilityRun>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzedFrameInfo {
    pub width: u32,
    pub height: u32,
    /// When the capture backend produced this frame, on its own clock.
    ///
    /// **Read what this DOES and DOES NOT date.** It dates the FRAME, and
    /// only the frame. It does not date the caller's snapshot, and so it
    /// does not answer "was the input to this observation stale?" — the
    /// runner captures the frame ITSELF, immediately before the work whose
    /// completion stamps the enclosing response's `evaluatedAt` — the
    /// analyzer on `/vision/analyze`, the assertion pass on
    /// `/vision/assert`. The gap between the two therefore measures capture
    /// plus that work (tens to hundreds of ms for `color` over a large
    /// frame) and never how old the caller's snapshot is. The three
    /// snapshot-only
    /// analyzers (layout, typography, elements) never read the frame at all,
    /// so on those paths this timestamp describes a resource that did not
    /// participate in the observation.
    ///
    /// Dating the INPUT would need a producer-minted capture time on
    /// [`qontinui_vision_core::ElementSnapshot`], which carries `elements`
    /// and `snapshot_id` and no timestamp. Until it does, a stale snapshot
    /// posted to a live runner is still undetectable from this response, and
    /// this field must not be read as evidence that it is not.
    ///
    /// Never absent. Every [`FrameSource`] the runner constructs stamps it,
    /// so a frame that exists has a capture time; a frame that does not
    /// exist is reported as a `frame` observation with `status: "unknown"`
    /// (its `unknown.code` and `unknown.detail` say why), which carries no
    /// value and therefore no `capturedAt`.
    pub captured_at: chrono::DateTime<chrono::Utc>,
    /// Device pixel ratio of the capture: `1.0` unscaled, `2.0` Retina. The
    /// snapshot's geometry is in CSS pixels while the frame's is in device
    /// pixels, so a consumer comparing the two needs this number and had no
    /// way to obtain it from this response.
    pub scale_factor: f64,
    /// Where the frame came from — the runner's own window, a region of it,
    /// a synthetic buffer, or an external device/app.
    ///
    /// Spelled `snake_case` on the wire, matching the two other enums these
    /// responses carry (`verdict.state`, `snapshotAttribution.state`) rather
    /// than the Rust variant names. `captureBackend` below is PascalCase
    /// instead, and deliberately so: that spelling already ships on
    /// `CaptureResponse.captureBackend` and changing it would break a
    /// consumer. This field has no such precedent — this is the first route
    /// to put `FrameSourceKind` on a wire at all — so it takes the local
    /// convention while it still can.
    pub kind: &'static str,
    /// Which capture backend produced a runner-window frame, in the same
    /// wire spelling the capture routes use (`Webview2CapturePreview` or
    /// `MonitorCrop`).
    ///
    /// **`None` here is a STATEMENT, not a gap.** The rule is exact:
    /// `Some` iff `kind == "window"`. A runner-window frame always names the
    /// backend that produced it; every other `kind` has no runner-window
    /// backend to name, so the field is empty by construction rather than
    /// unrecorded ([`qontinui_vision_core::FrameSource::capture_backend`]
    /// specifies exactly that). Note what does and does not protect that
    /// `iff`: stating it as a rule over `kind` keeps the DOC readable, but a
    /// future variant that is itself a runner-window path would break the
    /// rule, and prose cannot notice. What actually catches that is
    /// [`frame_source_kind_label`]'s exhaustive match with no `_` arm — a
    /// new variant fails the build and forces this doc to be reconsidered.
    ///
    /// One caveat this doc owes an older consumer: because the field is
    /// omitted rather than sent as `null`, its absence is byte-identical to
    /// what a runner build predating this change returns. The non-optional
    /// `snapshotAttribution` on the enclosing response is the build marker —
    /// if that key is present, the build is new and this omission is the
    /// statement above; if it is not, the whole response predates it and
    /// says nothing either way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_backend: Option<String>,
}

impl AnalyzeResponse {
    /// Build the response from the analyzer's result and the inputs it ran
    /// over, deriving every projected field in ONE place.
    ///
    /// The handler used to assemble this literally, and that is how the
    /// `FrameSource` fields were lost: a struct literal at a call site can
    /// drop a projection without anything failing, and the only test that
    /// could have caught it would have had to build the same literal by
    /// hand. Naming the projection gives it a seam a test can hold — see
    /// [`AssertResponse::of`], which exists for the same reason.
    fn of(
        analyzer: qontinui_vision_core::Analyzer,
        result: qontinui_vision_core::AnalyzerResult,
        frame: Option<&Frame>,
        frame_error: Option<CaptureUnknown>,
        snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
        evaluated_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let frame = frame_observation(frame, frame_error.as_ref());
        // Destructured exhaustively, with no `..`, so a field vision-core
        // adds to `AnalyzerResult` fails THIS build until it is either
        // forwarded or deliberately dropped here. `image_values` is the
        // field a field-by-field projection was most likely to lose.
        // `conclusive` is derived from `verdict` by construction, so the
        // wire carries the verdict and not the redundant bit.
        let qontinui_vision_core::AnalyzerResult {
            verdict,
            conclusive: _,
            coverage,
            findings,
            image_values,
        } = result;
        let provenance = analyze_provenance(
            analyzer,
            &verdict,
            &findings,
            &frame,
            snapshot,
            evaluated_at,
        );
        Self {
            analyzer,
            provenance,
            findings,
            verdict,
            coverage,
            frame,
            evaluated_at,
            snapshot_attribution: SnapshotAttribution::of(snapshot),
            image_values,
            text_hidden_frame: None,
            text_hidden_frame_error: None,
            text_visibility: None,
        }
    }

    /// Report frame B: its provenance, why it is missing, and the runner
    /// arm's hide/restore record.
    fn with_text_hidden(mut self, text_hidden: TextHidden) -> Self {
        self.text_hidden_frame = text_hidden.frame.as_ref().map(AnalyzedFrameInfo::of);
        self.text_hidden_frame_error = text_hidden.error;
        self.text_visibility = text_hidden.run;
        self
    }
}

impl AnalyzedFrameInfo {
    /// Project a captured [`Frame`] onto the wire, carrying its
    /// [`FrameSource`] provenance rather than narrowing it away.
    ///
    /// This projection used to be `{width, height}` written inline at the
    /// response-construction site, which silently discarded `captured_at`,
    /// `scale_factor`, `kind` and `capture_backend` — information the frame
    /// was already holding. Naming the projection puts the widening in one
    /// place, so the next field added to `FrameSource` has a single site to
    /// reach the wire through.
    fn of(frame: &Frame) -> Self {
        Self {
            width: frame.width,
            height: frame.height,
            captured_at: frame.source.captured_at,
            scale_factor: frame.source.scale_factor,
            kind: frame_source_kind_label(frame.source.kind),
            capture_backend: capture_backend_label(frame),
        }
    }
}

/// What a vision response can say about the identity of the snapshot it was
/// handed.
///
/// Three states, kept apart deliberately. Collapsing them into one
/// `Option<String>` — the obvious shape — would make "no snapshot was
/// supplied" byte-identical to "a snapshot was supplied and carried no id",
/// and those call for different action: the first is a caller that asked for
/// a frame-only analysis, the second is a producer that mints no id yet.
/// [`qontinui_vision_core::ElementSnapshot::snapshot_id`] names the
/// unattributed case "a first-class state ... not a defect", which it can
/// only stay if the wire can express it.
///
/// Serialized like [`qontinui_vision_core::AnalyzerVerdict`]: an internally
/// tagged `state` plus the payload the state carries.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SnapshotAttribution {
    /// A snapshot was supplied and carried a producer-minted id. The token
    /// is opaque and echoed verbatim — the runner neither parses nor
    /// validates it.
    Attributed {
        #[serde(rename = "snapshotId")]
        snapshot_id: String,
    },
    /// A snapshot was supplied and carried NO id. The analysis is legitimate
    /// and simply cannot be attributed to a capture — expected today, since
    /// no producer mints the id yet.
    Unattributed,
    /// No snapshot was supplied at all. Any snapshot-derived field in this
    /// response (`coverage` above all) is absent for that reason and for no
    /// other.
    Absent,
}

impl SnapshotAttribution {
    fn of(snapshot: Option<&qontinui_vision_core::ElementSnapshot>) -> Self {
        match snapshot {
            None => Self::Absent,
            Some(s) => match &s.snapshot_id {
                Some(id) => Self::Attributed {
                    snapshot_id: id.clone(),
                },
                None => Self::Unattributed,
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertRequest {
    pub assertions: Vec<qontinui_vision_core::Assertion>,
    /// Snapshot supplied by the caller.
    #[serde(default)]
    pub snapshot: Option<qontinui_vision_core::ElementSnapshot>,
    /// Optional OCR blocks the caller pre-fetched via `vision/extract`.
    /// `contains_text` assertions on regions / elements without
    /// snapshot text fall back to these.
    #[serde(default)]
    pub ocr_blocks: Option<Vec<vision_ai::OcrBlock>>,
    /// Optional vision target. `None` asserts against the runner's own
    /// desktop window; a device/app id sources the frame from that target
    /// instead — see [`super::vision_frame_source`].
    #[serde(default)]
    pub target: Option<String>,
    /// A journey edge-observation id (plan
    /// 2026-09-20-ui-bridge-represents-the-users-path-and-the-passage-of-time
    /// Phase 4): the timeline stored on that ledger row is what the timeline
    /// assertions (`animation_settled`, `settled_within`,
    /// `state_entered_within`) evaluate against. A ref that does not resolve
    /// to a stored timeline leaves those assertions `unknown`, with the
    /// resolution's own code — never an error-as-pass. The ref is scoped to
    /// the app the assertions are about: `target` when one is sent, else the
    /// runner's own app (the default frame source); a ref naming another
    /// app's observation does not resolve.
    #[serde(default, alias = "timeline_ref")]
    pub timeline_ref: Option<String>,
    /// Optional: frame B, the text-hidden twin of the frame this call
    /// captures, supplied by the caller. See [`TextHiddenFrameRequest`].
    #[serde(default)]
    pub text_hidden_frame: Option<TextHiddenFrameRequest>,
    /// Optional, only with `textHiddenFrame`: the ids of the text elements
    /// the producer reports it hid in that frame. Supplied, a text element
    /// not in it is unmeasured ("not reported hidden"); absent, the hide is
    /// inferred from the pixels. Passed to vision-core as `text_hidden_ids`.
    #[serde(default)]
    pub text_hidden_ids: Option<Vec<String>>,
    /// Optional: take frame B HERE — the runner arm of plan Phase 16 step 2.
    /// The runner captures the frame as usual, hides every glyph in its OWN
    /// webview (`control/text-visibility`), captures frame B, and restores the
    /// page, all inside this request; the response's `textVisibility` says
    /// what the page answered and whether it ended restored. Only for the
    /// runner's own window (`target` absent), exclusive with
    /// `textHiddenFrame`, and only when something in the request reads frame
    /// B and a `snapshot` places the text it is read at. The hide is a dev
    /// control: it works only where the webview opted
    /// into dev controls (a Vite dev runner, after qontinui-runner#2311), and
    /// everywhere else — every exe-mode runner — answers
    /// `capability_unavailable_in_build`, reported in `textHiddenFrameError`.
    #[serde(default)]
    pub capture_text_hidden: bool,
    /// Optional, for `matches_isolated_render`: in-situ captures keyed by the
    /// assertion's `component` id — the SDK's
    /// `GET /control/component/:id/capture` answer. A component it does not
    /// carry is fetched from `target` (the runner's own webview when absent);
    /// a capture neither supplied nor fetchable leaves that assertion
    /// `unknown{input_missing}`, explained in `componentInputs`.
    #[serde(default)]
    pub component_captures:
        Option<std::collections::HashMap<String, qontinui_vision_core::ComponentCapture>>,
}

impl RequestHints for AssertRequest {
    fn shape_error_suggestions() -> Option<Vec<String>> {
        Some(vec![
            "Required field: `assertions` (array of Assertion objects). \
             Each assertion has a `type` discriminator plus type-specific fields."
                .to_string(),
            "Assertion `type` values: no_overlap, element_above, contains_text, \
             text_fits_container, aligned_horizontally, aligned_vertically, color_within, \
             typography_consistent, no_layout_shift_since, no_clipping, animation_settled, \
             contrast_meets_wcag, image_palette_within, no_near_duplicate_images, \
             no_placeholder_images, image_focal_visible, transparent_image_legible, \
             salience_order, image_sharpness_at_least, image_blockiness_within, \
             image_loaded, image_resolution_sufficient, image_not_distorted, \
             image_dims_reserved, lcp_image_prioritized, image_has_text_alternative, \
             image_not_oversized, image_weight_within, offscreen_image_lazy, \
             no_duplicate_images, settled_within, state_entered_within, \
             text_over_image_contrast, matches_isolated_render."
                .to_string(),
            "Optional top-level fields: `snapshot` (ElementSnapshot from /discover), \
             `ocr_blocks` (from /vision/extract), `target` (device/app id), \
             `timelineRef` (a journey edge-observation id whose stored timeline the \
             timeline assertions read; it resolves only within the app the request is \
             about — `target` when sent, else the runner's own app — so a ref from \
             another app leaves them unknown), \
             `textHiddenFrame` ({pngBase64} or {sha256}: frame B, text hidden, a PNG of the \
             frame's size; bodies up to 32 MiB, from a non-browser caller or the runner's own \
             UI only — 2 MiB from any other) with an optional `textHiddenIds`, or \
             `captureTextHidden: true` (the runner hides its own webview's text for frame B; \
             only with a text_over_image_contrast assertion, which reads it, and a \
             `snapshot`). For matches_isolated_render: `componentCaptures` \
             ({<componentId>: ComponentCapture}, the SDK's `control/component/:id/capture` \
             answer); omitted, the runner fetches the in-situ capture from `target` (its own \
             webview when absent). The named baseline is read from the durable \
             `vision/component-baseline` store."
                .to_string(),
        ])
    }
    fn shape_error_data() -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "allowedAssertionTypes": [
                "no_overlap",
                "element_above",
                "contains_text",
                "text_fits_container",
                "aligned_horizontally",
                "aligned_vertically",
                "color_within",
                "typography_consistent",
                "no_layout_shift_since",
                "no_clipping",
                "animation_settled",
                "contrast_meets_wcag",
                "image_palette_within",
                "no_near_duplicate_images",
                "no_placeholder_images",
                "image_focal_visible",
                "transparent_image_legible",
                "salience_order",
                "image_sharpness_at_least",
                "image_blockiness_within",
                "image_loaded",
                "image_resolution_sufficient",
                "image_not_distorted",
                "image_dims_reserved",
                "lcp_image_prioritized",
                "image_has_text_alternative",
                "image_not_oversized",
                "image_weight_within",
                "offscreen_image_lazy",
                "no_duplicate_images",
                "settled_within",
                "state_entered_within",
                "text_over_image_contrast",
                "matches_isolated_render"
            ],
            "exampleAssertion": {
                "type": "no_overlap",
                "elements": ["element-id-a", "element-id-b"]
            }
        }))
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertResponse {
    pub results: Vec<qontinui_vision_core::AssertionResult>,
    /// The whole call's verdict, three-way, by fixed precedence: `failed` if
    /// any assertion failed, else `unknown` if any could not be evaluated,
    /// else `passed`. An EMPTY assertion list is `unknown` — nothing was
    /// evaluated, so nothing held. Replaced a two-state boolean, under which
    /// `false` could not say whether anything actually FAILED.
    pub outcome: qontinui_vision_core::AssertionOutcome,
    /// How many results landed in each outcome.
    pub outcome_counts: OutcomeCounts,
    /// Where this answer came from, in the Observation envelope's provenance
    /// shape. `producer` is `vision-core/assertions` at the linked
    /// vision-core version; `coverage` counts assertions (`considered` = all,
    /// `measured` = passed + failed, one unmeasured `assertion` entry per
    /// unknown code); `observedAt` is the frame's capture time when a frame
    /// was captured (the image assertions read it) and `null` otherwise — the
    /// snapshot carries no time; `confidence` is the weakest result
    /// confidence, `null` when every verdict was deduced; `cache` is `null`;
    /// `source` is the `snapshotAttribution` object.
    pub provenance: Provenance,
    /// The frame this call captured, as ONE observation (see
    /// [`AnalyzeResponse::frame`]); it replaced an optional frame plus a
    /// separate error-string key.
    ///
    /// Only the L1 image assertions read the frame (`image_palette_within`,
    /// `no_near_duplicate_images`, `no_placeholder_images`,
    /// `transparent_image_legible`, `salience_order`,
    /// `image_sharpness_at_least`, `image_blockiness_within`, and
    /// `text_over_image_contrast`, which also reads frame B). A verdict one
    /// of those rests on pixels states a `confidence`, because a pixel read
    /// from a composited frame is an estimate. Every other assertion
    /// (`image_focal_visible` included: it reads media facts) evaluates from
    /// the snapshot, the OCR blocks or the baseline registry, and for those
    /// this describes a resource that did not feed the verdict. It is
    /// reported either way, because a caller cannot otherwise tell what the
    /// runner was looking at when it answered.
    ///
    /// `status: "unknown"` states that no frame was captured, and
    /// `unknown.code` / `unknown.detail` say why. The pixel-reading image
    /// assertions answer `unknown` without one (a slot placeholder marker can
    /// still fail `no_placeholder_images`).
    pub frame: Observation<AnalyzedFrameInfo>,
    /// What the evaluator actually had to work with, computed from the
    /// snapshot itself rather than from any producer's claim — the same
    /// [`qontinui_vision_core::SnapshotCoverage::of`] the analyze path uses,
    /// over the snapshot this handler was already handed.
    ///
    /// **Same function, different PRESENCE rule.** Here `coverage` is
    /// present exactly when a snapshot was supplied, because this handler
    /// counts unconditionally. On [`AnalyzeResponse`] it can be absent even
    /// with a snapshot in hand, because the analyzer decides. Do not read a
    /// missing `coverage` on one as meaning what it means on the other.
    ///
    /// An assert-only consumer previously got no answer at all to "what did
    /// this cover", while the analyze path had carried one since
    /// `SnapshotCoverage` landed. Every assertion in the DSL reads the
    /// snapshot (the image assertions too, to find the image's box), so a
    /// `passed: true` over an impoverished snapshot is exactly as vacuous
    /// here as an empty finding list is there.
    ///
    /// **`None` is a STATEMENT, not a gap**: no snapshot was supplied, so
    /// there was nothing to count — `snapshotAttribution.state == "absent"`
    /// says the same thing from the other side. It never means "counting was
    /// skipped" or "the count was unavailable"; the pass is pure,
    /// O(elements) and cannot fail once a snapshot exists.
    ///
    /// Build-marker caveat, shared with `frame` above and with
    /// `frame.captureBackend`: the field is OMITTED rather than sent as
    /// `null`, so its absence is byte-identical to what a runner build
    /// predating this change returns. The non-optional `snapshotAttribution`
    /// is the build marker — if that key is present the build is new and
    /// this omission is the statement above; if it is not, the response
    /// predates the change and says nothing either way.
    ///
    /// Note `withStacking` counts POPULATED stacking ranks and asserts
    /// nothing about whether the producer resolved them correctly, so a high
    /// value is not by itself a trust signal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<qontinui_vision_core::SnapshotCoverage>,
    /// When these assertions finished evaluating, on the runner's clock.
    ///
    /// `frame.capturedAt` dates the frame, which only the L1 image
    /// assertions consult — for every other assertion it dates a resource
    /// the verdict did not read. This is the only time that dates the
    /// ANSWER, and it is never absent. A failing gate line that cannot
    /// be aged is a failing gate line a reviewer cannot separate from a
    /// stale one.
    pub evaluated_at: chrono::DateTime<chrono::Utc>,
    /// Identity of the snapshot these assertions were evaluated against. See
    /// [`SnapshotAttribution`] for why this is three states rather than an
    /// `Option<String>`.
    ///
    /// Named `snapshotAttribution` rather than `snapshot` so it cannot be
    /// confused with the REQUEST's `snapshot` field, which is an
    /// `ElementSnapshot` and a completely different shape.
    pub snapshot_attribution: SnapshotAttribution,
    /// How the request's `timelineRef` resolved; omitted when none was sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeline_ref: Option<TimelineRefResolution>,
    /// Provenance of frame B (`textHiddenFrame` supplied, or taken under
    /// `captureTextHidden`), when there is one. Only
    /// `text_over_image_contrast` reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_hidden_frame: Option<AnalyzedFrameInfo>,
    /// Why there is no frame B although the request asked for one. Without
    /// it `text_over_image_contrast` is `unknown{needs_multi_frame_input}`;
    /// this says why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_hidden_frame_error: Option<String>,
    /// `captureTextHidden` only: what the runner's webview answered to the
    /// hide and the restore, and whether the page ended restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_visibility: Option<super::text_visibility::TextVisibilityRun>,
    /// One entry per distinct `(component, baseline)` pair named by the
    /// request's `matches_isolated_render` assertions (repeats are merged):
    /// what its baseline and in-situ capture resolved to. Omitted when the
    /// request has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub component_inputs: Vec<ComponentInputReport>,
}

/// How a `/vision/assert` `timelineRef` resolved.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineRefResolution {
    /// The edge-observation id as sent.
    pub id: String,
    /// The app the ref was resolved within.
    pub app_id: String,
    /// Whether a stored timeline was loaded and fed to the evaluator.
    pub loaded: bool,
    /// Why not, when it was not: the code every timeline assertion then
    /// carries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<qontinui_vision_core::UnknownInfo>,
}

impl TimelineRefResolution {
    /// Map a ledger lookup to the timeline to evaluate against and the
    /// resolution the response reports. Pure.
    pub(crate) fn of(
        id: &str,
        app_id: &str,
        lookup: crate::journey::read::TimelineRefLookup,
    ) -> (
        Option<Box<qontinui_vision_core::ChangeTimeline>>,
        TimelineRefResolution,
    ) {
        use crate::journey::read::{LedgerUnavailable, TimelineRefLookup as L};
        use qontinui_vision_core::{UnknownCode as C, UnknownInfo};
        let fail = |code: C, detail: String| {
            (
                None,
                TimelineRefResolution {
                    id: id.to_string(),
                    app_id: app_id.to_string(),
                    loaded: false,
                    unknown: Some(UnknownInfo::new(code, detail)),
                },
            )
        };
        match lookup {
            L::Found(t) => (
                Some(t),
                TimelineRefResolution {
                    id: id.to_string(),
                    app_id: app_id.to_string(),
                    loaded: true,
                    unknown: None,
                },
            ),
            L::NotFound => fail(
                C::NoObservations,
                format!("timelineRef {id:?} names no journey edge observation of app {app_id:?}"),
            ),
            L::NoTimeline => fail(
                C::InputMissing,
                format!(
                    "journey edge observation {id:?} recorded no timeline (the action sent \
                     `timeline: false`, or its choke point records none)"
                ),
            ),
            L::Withdrawn(at) => fail(
                C::StaleInput,
                format!("journey edge observation {id:?} was withdrawn at {at}"),
            ),
            L::Unparseable => fail(
                C::ProducerFailed,
                format!("the timeline stored on journey edge observation {id:?} does not parse"),
            ),
            L::Unavailable(LedgerUnavailable::SchemaAbsent) => fail(
                C::LedgerSchemaAbsent,
                "the journey tables do not exist in this database".to_string(),
            ),
            L::Unavailable(LedgerUnavailable::Failed(e)) => fail(
                C::ProducerFailed,
                format!("the journey ledger could not be read: {e}"),
            ),
        }
    }

    /// Give every timeline assertion that came back `unknown` for want of a
    /// timeline this resolution's code and detail, so the reader sees WHY the
    /// ref did not supply one rather than the generic "no timeline".
    pub(crate) fn annotate(&self, results: &mut [qontinui_vision_core::AssertionResult]) {
        let Some(why) = &self.unknown else {
            return;
        };
        for r in results.iter_mut() {
            let is_timeline = matches!(
                r.assertion,
                qontinui_vision_core::Assertion::AnimationSettled { .. }
                    | qontinui_vision_core::Assertion::SettledWithin { .. }
                    | qontinui_vision_core::Assertion::StateEnteredWithin { .. }
            );
            if is_timeline && r.outcome.is_unknown() {
                r.code = Some(why.code);
                r.detail = Some(why.detail.clone());
            }
        }
    }
}

impl AssertResponse {
    /// Build the response from the evaluated results and the snapshot they
    /// were evaluated against, deriving every snapshot-provenance field in
    /// ONE place.
    ///
    /// The handler used to assemble this literally, which is how a
    /// projection loses a field without anything failing — the same silent
    /// narrowing that discarded `FrameSource` at the analyze construction
    /// site. Naming the projection gives it a seam a test can hold.
    fn of(
        results: Vec<qontinui_vision_core::AssertionResult>,
        snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
        frame: Option<&Frame>,
        frame_error: Option<CaptureUnknown>,
        evaluated_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        let frame = frame_observation(frame, frame_error.as_ref());
        let outcome_counts = OutcomeCounts::of(&results);
        let provenance = assert_provenance(&results, &frame, snapshot, evaluated_at);
        Self {
            outcome: outcome_counts.outcome(),
            outcome_counts,
            provenance,
            results,
            frame,
            // The same function the analyze path calls, over the snapshot
            // this handler already holds: pure, O(elements), and it cannot
            // fail. A second implementation here would be free to drift from
            // that one, which is the defect `coverage.rs`'s own module doc
            // was written about.
            coverage: snapshot.map(qontinui_vision_core::SnapshotCoverage::of),
            evaluated_at,
            snapshot_attribution: SnapshotAttribution::of(snapshot),
            timeline_ref: None,
            text_hidden_frame: None,
            text_hidden_frame_error: None,
            text_visibility: None,
            component_inputs: Vec::new(),
        }
    }

    /// Report frame B: its provenance, why it is missing, and the runner
    /// arm's hide/restore record.
    fn with_text_hidden(mut self, text_hidden: TextHidden) -> Self {
        self.text_hidden_frame = text_hidden.frame.as_ref().map(AnalyzedFrameInfo::of);
        self.text_hidden_frame_error = text_hidden.error;
        self.text_visibility = text_hidden.run;
        self
    }
}

/// Project a capture attempt onto the wire as an observation, stamped now.
///
/// `measured`: the frame's [`AnalyzedFrameInfo`], `observedAt` = its capture
/// time, `source` = [`frame_source_projection`]. `unknown`: the
/// [`CaptureUnknown`]'s code with its detail, and `observedAt: null` (no
/// sample was taken). Neither a frame nor a reason (no capture was asked for)
/// is `unknown{producer_not_run}`.
fn frame_observation(
    frame: Option<&Frame>,
    error: Option<&CaptureUnknown>,
) -> Observation<AnalyzedFrameInfo> {
    let evaluated_at = chrono::Utc::now();
    let producer = runner_producer(FRAME_PRODUCER_ID);
    match (frame, error) {
        (Some(f), _) => Observation::measured(
            AnalyzedFrameInfo::of(f),
            Provenance::new(producer, evaluated_at, ObservationCoverage::full(1))
                .with_observed_at(f.source.captured_at)
                .with_source(frame_source_projection(f)),
        ),
        (None, Some(e)) => Observation::unknown(
            e.code,
            format!("frame capture failed: {}", e.detail),
            Provenance::new(producer, evaluated_at, ObservationCoverage::default()),
        ),
        (None, None) => Observation::unknown(
            UnknownCode::ProducerNotRun,
            "no frame capture was attempted",
            Provenance::new(producer, evaluated_at, ObservationCoverage::default()),
        ),
    }
}

/// Per-outcome tally of an assert call's results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeCounts {
    pub passed: u64,
    pub failed: u64,
    pub unknown: u64,
}

impl OutcomeCounts {
    fn of(results: &[qontinui_vision_core::AssertionResult]) -> Self {
        let mut c = Self::default();
        for r in results {
            match r.outcome {
                qontinui_vision_core::AssertionOutcome::Passed => c.passed += 1,
                qontinui_vision_core::AssertionOutcome::Failed => c.failed += 1,
                qontinui_vision_core::AssertionOutcome::Unknown => c.unknown += 1,
            }
        }
        c
    }

    /// Fixed precedence failed > unknown > passed; zero results is `unknown`.
    fn outcome(&self) -> qontinui_vision_core::AssertionOutcome {
        use qontinui_vision_core::AssertionOutcome as O;
        if self.failed > 0 {
            O::Failed
        } else if self.unknown > 0 || self.passed == 0 {
            O::Unknown
        } else {
            O::Passed
        }
    }
}

/// The `snapshotAttribution` object, as a provenance `source`.
fn attribution_source(
    snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
) -> Option<Map<String, Value>> {
    match serde_json::to_value(SnapshotAttribution::of(snapshot)) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// The weakest of a set of reported confidences; `None` when none was
/// reported (every item was a deduction).
fn weakest_confidence(cs: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    cs.flatten().map(model_confidence).reduce(f64::min)
}

fn analyze_provenance(
    analyzer: qontinui_vision_core::Analyzer,
    verdict: &qontinui_vision_core::AnalyzerVerdict,
    findings: &[qontinui_vision_core::Finding],
    frame: &Observation<AnalyzedFrameInfo>,
    snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
    evaluated_at: chrono::DateTime<chrono::Utc>,
) -> Provenance {
    use qontinui_vision_core::{Analyzer as A, AnalyzerVerdict as V};
    let coverage = match verdict {
        V::Checked => ObservationCoverage::full(1),
        // Degraded: the findings stand, but the question was not measured IN
        // FULL, so it counts as unmeasured — `measured + Σ unmeasured.count ==
        // considered`. The verdict, not the coverage, separates degraded from
        // blocked.
        V::Degraded { code, .. } | V::Blocked { code, .. } => ObservationCoverage {
            considered: 1,
            measured: 0,
            unmeasured: vec![UnmeasuredDimension::new(analyzer.name(), 1, *code)],
        },
    };
    // No `_` arm: a new analyzer must decide whether it reads the frame.
    let reads_frame = match analyzer {
        A::Color | A::Dynamic | A::Image => true,
        A::Layout | A::Typography | A::Elements => false,
    };
    let mut p = Provenance::new(Producer::vision_core(analyzer), evaluated_at, coverage);
    if reads_frame {
        if let Some(at) = frame.provenance().observed_at {
            p = p.with_observed_at(at);
        }
    }
    if let Some(c) = weakest_confidence(findings.iter().map(|f| f.confidence)) {
        p = p.with_confidence(c);
    }
    if let Some(src) = attribution_source(snapshot) {
        p = p.with_source(src);
    }
    p
}

fn assert_provenance(
    results: &[qontinui_vision_core::AssertionResult],
    frame: &Observation<AnalyzedFrameInfo>,
    snapshot: Option<&qontinui_vision_core::ElementSnapshot>,
    evaluated_at: chrono::DateTime<chrono::Utc>,
) -> Provenance {
    let mut by_code: Vec<(UnknownCode, u64)> = Vec::new();
    let mut measured = 0u64;
    for r in results {
        if r.outcome == qontinui_vision_core::AssertionOutcome::Unknown {
            // vision-core sets a code on every unknown outcome; a result that
            // arrives without one is counted as `not_reported` rather than
            // dropped, so the coverage sum still holds.
            let code = r.code.unwrap_or(UnknownCode::NotReported);
            match by_code.iter_mut().find(|(c, _)| *c == code) {
                Some((_, n)) => *n += 1,
                None => by_code.push((code, 1)),
            }
        } else {
            measured += 1;
        }
    }
    let coverage = ObservationCoverage {
        considered: results.len() as u64,
        measured,
        unmeasured: by_code
            .into_iter()
            .map(|(code, n)| UnmeasuredDimension::new("assertion", n, code))
            .collect(),
    };
    let mut p = Provenance::new(assertions_producer(), evaluated_at, coverage);
    if let Some(at) = frame.provenance().observed_at {
        p = p.with_observed_at(at);
    }
    if let Some(c) = weakest_confidence(results.iter().map(|r| r.confidence)) {
        p = p.with_confidence(c);
    }
    if let Some(src) = attribution_source(snapshot) {
        p = p.with_source(src);
    }
    p
}

/// `vision-core/assertions` at the linked vision-core version. The crate
/// stamps its own version only through [`Producer::vision_core`], so the
/// version is read from there rather than duplicated here.
fn assertions_producer() -> Producer {
    let version = Producer::vision_core(qontinui_vision_core::Analyzer::Layout).version;
    Producer::new("vision-core/assertions", version)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineRequest {
    pub name: String,
    /// Snapshot to capture as the baseline. Caller supplies because the
    /// runner doesn't auto-discover here either.
    pub snapshot: qontinui_vision_core::ElementSnapshot,
    /// Optional: capture-spec for the baseline image. If absent, captures
    /// the full window with the PNG-strict contract.
    #[serde(default)]
    pub capture: Option<CaptureSpec>,
    /// Optional vision target. `None` baselines the runner's own desktop
    /// window; a device/app id sources the frame from that target instead —
    /// see [`super::vision_frame_source`].
    #[serde(default)]
    pub target: Option<String>,
}

impl RequestHints for BaselineRequest {
    fn shape_error_suggestions() -> Option<Vec<String>> {
        Some(vec![
            "Required fields: `name` (string identifier for the baseline), \
             `snapshot` (ElementSnapshot with an `elements` array from /discover). \
             Optional: `capture` (CaptureSpec), `target` (device/app id)."
                .to_string(),
            "Capture the snapshot first via POST /ui-bridge/sdk/discover or \
             /ui-bridge/control/discover, then pass the result here."
                .to_string(),
        ])
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineCreateResponse {
    pub name: String,
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    pub registered_at_unix_ms: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineListResponse {
    pub baselines: Vec<BaselineRegistryEntry>,
}

/// `POST /ui-bridge/vision/analyze` — run a named analyzer over a
/// captured frame + caller-supplied [`ElementSnapshot`]. Returns
/// structured findings; never pixels.
async fn vision_analyze_handler(
    State(state): State<Arc<ApiState>>,
    principal: Option<axum::Extension<crate::mcp::origin_guard::RequesterPrincipal>>,
    UiBridgeJson(req): UiBridgeJson<AnalyzeRequest>,
) -> Result<Json<ApiResponse<AnalyzeResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    // `target` selects the frame source: None = runner desktop (today's
    // behavior); a device/app id sources from that target. visual-audit relies
    // on this to analyze a paired device rather than the runner window.
    //
    // Frame capture is BEST-EFFORT and must not gate the analysis.
    //
    // Three of the six analyzers — layout, typography, elements — are pure
    // geometry over the caller's snapshot and never read a pixel, and
    // `analyzers::run` already answers the other three (color, dynamic,
    // image) with an explicit Blocked verdict when `frame` is `None`. Capturing first and `?`-ing
    // on failure therefore threw away every frameless analysis for a
    // resource none of them needed: with the Tauri window absent
    // (`frontendState: "window_missing"`, a headless or crashed UI) the
    // occlusion and overlap checks 500'd with "Runner window not found"
    // rather than answering from the snapshot in hand.
    refuse_untrusted_frame_b(
        principal.as_deref(),
        req.text_hidden_frame.is_some(),
        req.capture_text_hidden,
    )
    .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
    check_text_hidden_request(
        req.text_hidden_frame.as_ref(),
        req.text_hidden_ids.as_deref(),
        req.capture_text_hidden,
        req.target.as_deref(),
        // Only the `image` analyzer reads frame B (each image's `textContrast`).
        req.analyzer == qontinui_vision_core::Analyzer::Image,
        req.snapshot.is_some(),
    )
    .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    // Frame A, then frame B: the runner arm hides text only once frame A,
    // which must show it, is taken.
    let (frame, frame_error, text_hidden) = capture_frames(
        &state,
        &req.target,
        req.text_hidden_frame.as_ref(),
        req.text_hidden_ids.clone(),
        req.capture_text_hidden,
    )
    .await;

    // The analyzers are CPU-bound pure functions — the `image` analyzer
    // hashes, clusters and filters every image crop of a full frame — so
    // they run on the blocking pool, not inline on a tokio worker. The
    // owned frames, ids and snapshot move in and come back out for the
    // response.
    let analyzer = req.analyzer;
    let snapshot = req.snapshot;
    let (result, evaluated_at, frame, snapshot, text_hidden) = spawn_blocking_tracked(move || {
        let result = run_analyzer(
            analyzer,
            frame.as_ref(),
            text_hidden.frame.as_ref(),
            text_hidden.ids.as_deref(),
            snapshot.as_ref(),
        );
        // Stamped the instant the analyzer returns, not at response
        // assembly — `evaluatedAt` says when the observation was made, and
        // for a heavy analyzer over a large frame those are measurably
        // different moments.
        let evaluated_at = chrono::Utc::now();
        (result, evaluated_at, frame, snapshot, text_hidden)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!(
                "vision/analyze: analyzer task join error: {e}"
            ))),
        )
    })?;

    info!(
        "vision/analyze: analyzer={:?} findings={} verdict={:?} frame={}",
        analyzer,
        result.findings.len(),
        result.verdict,
        if frame.is_some() {
            "captured"
        } else {
            "absent"
        }
    );
    Ok(Json(ApiResponse::success(
        AnalyzeResponse::of(
            analyzer,
            result,
            frame.as_ref(),
            frame_error,
            snapshot.as_ref(),
            evaluated_at,
        )
        .with_text_hidden(text_hidden),
    )))
}

/// `POST /ui-bridge/vision/assert` — evaluate a list of declarative
/// assertions over a captured frame + caller-supplied snapshot/OCR.
/// Returns per-assertion pass/fail + reason.
///
/// `timelineRef` (alias `timeline_ref`) names a journey edge observation
/// whose stored timeline feeds the timeline assertions. It is SCOPED to the
/// request's app: `target` when one is sent, else the runner's own app
/// (`qontinui-runner`, the default frame source). A ref naming another app's
/// observation, an unknown id, a withdrawn row or a row with no timeline
/// leaves every timeline assertion `unknown` with that resolution's code —
/// reported in `timelineRef` on the response, never a pass.
async fn vision_assert_handler(
    State(state): State<Arc<ApiState>>,
    principal: Option<axum::Extension<crate::mcp::origin_guard::RequesterPrincipal>>,
    UiBridgeJson(mut req): UiBridgeJson<AssertRequest>,
) -> Result<Json<ApiResponse<AssertResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    // `target` selects the frame source: None = runner desktop (today's
    // behavior); a device/app id sources from that target. visual-audit relies
    // on this to assert against a paired device rather than the runner window.
    // Best-effort, for the same reason as `vision/analyze` above. Only the
    // L1 image assertions read `ctx.frame`, and without one their pixel
    // checks answer `unknown`; every other assertion evaluates from the
    // snapshot, the OCR blocks or the baseline registry. Capturing a frame
    // as a hard precondition made `no_overlap` and `no_clipping` unavailable
    // on a headless runner for a value they never consult.
    refuse_untrusted_frame_b(
        principal.as_deref(),
        req.text_hidden_frame.is_some(),
        req.capture_text_hidden,
    )
    .map_err(|e| (StatusCode::FORBIDDEN, Json(api_error(e))))?;
    check_text_hidden_request(
        req.text_hidden_frame.as_ref(),
        req.text_hidden_ids.as_deref(),
        req.capture_text_hidden,
        req.target.as_deref(),
        // Only `text_over_image_contrast` reads frame B.
        req.assertions.iter().any(|a| {
            matches!(
                a,
                qontinui_vision_core::Assertion::TextOverImageContrast { .. }
            )
        }),
        req.snapshot.is_some(),
    )
    .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    // Frame A, then frame B (see the analyze handler).
    let (frame, frame_error, text_hidden) = capture_frames(
        &state,
        &req.target,
        req.text_hidden_frame.as_ref(),
        req.text_hidden_ids.clone(),
        req.capture_text_hidden,
    )
    .await;

    // Project the registry into the vision-core BaselineEntry map
    // (matches the assertion DSL's expected shape).
    let baselines_owned: std::collections::HashMap<String, qontinui_vision_core::BaselineEntry> = {
        let guard = state.vision_baselines.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error("vision_baselines mutex poisoned")),
            )
        })?;
        guard
            .iter()
            .map(|(k, v)| (k.clone(), qontinui_vision_core::BaselineEntry::from(v)))
            .collect()
    };

    // `matches_isolated_render`: the named baselines from the durable store,
    // and the in-situ captures from `componentCaptures` or a fetch from
    // `target`. Missing either leaves that assertion unknown{input_missing}.
    let (component_baselines, component_captures, component_inputs) = gather_component_inputs(
        &state,
        &req.assertions,
        req.component_captures.take(),
        req.target.as_deref(),
    )
    .await;

    // `timelineRef`: the timeline stored on that journey edge row (plan
    // 2026-09-20 Phase 4). Unresolved, the timeline assertions stay unknown.
    // Read before the blocking hop, which only evaluates.
    let (timeline, timeline_ref) = match req.timeline_ref.as_deref() {
        None => (None, None),
        Some(id) => {
            let app_id = req
                .target
                .as_deref()
                .unwrap_or(crate::spec_api::storage::RUNNER_APP_ID);
            let lookup =
                crate::journey::read::read_timeline_by_id(&state.app_state.pg_db, app_id, id).await;
            let (t, resolution) = TimelineRefResolution::of(id, app_id, lookup);
            (t, Some(resolution))
        }
    };

    // Evaluated on the blocking pool for the same reason as the analyze
    // handler: the L1 image assertions read the frame and hash, cluster and
    // filter image crops. Everything the evaluation borrows moves in owned;
    // the frame and snapshot come back out for the response.
    let AssertRequest {
        assertions,
        snapshot,
        ocr_blocks,
        target: _,
        timeline_ref: _,
        // Consumed above, by `check_text_hidden_request` and
        // `capture_frames`: frame B now travels in `text_hidden`.
        text_hidden_frame: _,
        text_hidden_ids: _,
        capture_text_hidden: _,
        // Taken above by `gather_component_inputs`.
        component_captures: _,
    } = req;
    let (mut results, evaluated_at, frame, snapshot, text_hidden) =
        spawn_blocking_tracked(move || {
            let ocr_borrowed: Option<Vec<qontinui_vision_core::OcrBlockRef<'_>>> =
                ocr_blocks.as_ref().map(|blocks| {
                    blocks
                        .iter()
                        .map(|b| qontinui_vision_core::OcrBlockRef {
                            bbox: qontinui_vision_core::Region {
                                // OCR blocks are detected INSIDE a frame, so their
                                // origin is a buffer index and can never be negative —
                                // `OcrBbox` stays u32 and the widening cast is lossless.
                                x: b.bbox.x as i32,
                                y: b.bbox.y as i32,
                                w: b.bbox.w,
                                h: b.bbox.h,
                            },
                            text: b.text.as_str(),
                            confidence: b.confidence,
                        })
                        .collect()
                });

            let results = evaluate_assertions(
                &assertions,
                snapshot.as_ref(),
                frame.as_ref(),
                text_hidden.frame.as_ref(),
                text_hidden.ids.as_deref(),
                ocr_borrowed.as_deref(),
                Some(&baselines_owned),
                timeline.as_deref(),
                component_baselines.as_ref(),
                component_captures.as_ref(),
            );
            // See the analyze handler: stamped when evaluation finishes, not at
            // response assembly.
            let evaluated_at = chrono::Utc::now();
            (results, evaluated_at, frame, snapshot, text_hidden)
        })
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!(
                    "vision/assert: evaluation task join error: {e}"
                ))),
            )
        })?;
    if let Some(resolution) = &timeline_ref {
        resolution.annotate(&mut results);
    }
    info!(
        "vision/assert: {} assertions, {} passed, {} failed",
        results.len(),
        results.iter().filter(|r| r.passed).count(),
        results.iter().filter(|r| !r.passed).count()
    );

    let mut response = AssertResponse::of(
        results,
        snapshot.as_ref(),
        frame.as_ref(),
        frame_error,
        evaluated_at,
    )
    .with_text_hidden(text_hidden);
    response.timeline_ref = timeline_ref;
    response.component_inputs = component_inputs;
    Ok(Json(ApiResponse::success(response)))
}

/// `POST /ui-bridge/vision/baseline` — capture a baseline image + record
/// the snapshot's bboxes under `name`. Subsequent
/// `Assertion::NoLayoutShiftSince { baseline: name }` checks compare
/// against the recorded bboxes.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
async fn vision_baseline_handler(
    State(state): State<Arc<ApiState>>,
    UiBridgeJson(req): UiBridgeJson<BaselineRequest>,
) -> Result<Json<ApiResponse<BaselineCreateResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    // `target` selects the frame source: None = runner desktop (today's
    // behavior); a device/app id sources from that target so a baseline can be
    // captured from a paired device rather than the runner window.
    let provider = resolve_frame_provider(&state, &req.target)
        .await
        .map_err(|e| e.to_json_err())?;
    let frame = provider.frame(&state).await.map_err(|e| e.to_json_err())?;

    // Encode for storage. Use PNG-strict so the baseline is lossless.
    let capture_req: CaptureRequest = match req.capture {
        Some(spec) => spec.into(),
        None => CaptureRequest {
            contract: Some("png_strict".into()),
            ..Default::default()
        },
    };
    let contract = resolve_contract(capture_req.contract.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;
    let crop = resolve_crop_region(
        &state,
        &capture_req.region,
        &capture_req.element,
        frame.width,
        frame.height,
    )
    .await
    .map_err(|(code, msg)| (code, Json(api_error(msg))))?;
    let pipeline = build_pipeline(contract, crop, Vec::new(), Vec::new());
    let bytes = pipeline.run(frame).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(e.to_string())),
        )
    })?;
    let decoded = image::load_from_memory(&bytes).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("decode: {}", e))),
        )
    })?;
    let width = decoded.width();
    let height = decoded.height();

    // Cache the image under (baseline-name).
    let cache_key =
        qontinui_vision_core::sha256_of(format!("v=1|baseline|name={}", req.name).as_bytes());
    let hit = state
        .vision_cache
        .put(&cache_key, &bytes, "png")
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("cache put: {}", e))),
            )
        })?;

    let element_bboxes = baseline_element_bboxes(&req.snapshot);
    let registered_at_unix_ms = chrono::Utc::now().timestamp_millis();
    let entry = BaselineRegistryEntry {
        name: req.name.clone(),
        sha256: hit.sha256_hex.clone(),
        width,
        height,
        registered_at_unix_ms,
        element_bboxes,
        snapshot_id: req.snapshot.snapshot_id.clone(),
    };

    {
        let mut guard = state.vision_baselines.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error("vision_baselines mutex poisoned")),
            )
        })?;
        guard.insert(req.name.clone(), entry);
    }

    info!(
        "vision/baseline: name={} sha={} {}x{}",
        req.name,
        &hit.sha256_hex[..12],
        width,
        height
    );

    Ok(Json(ApiResponse::success(BaselineCreateResponse {
        name: req.name,
        sha256: hit.sha256_hex,
        width,
        height,
        registered_at_unix_ms,
    })))
}

/// `GET /ui-bridge/vision/baselines` — list registered baselines for the
/// current runner instance.
async fn vision_baselines_list_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<BaselineListResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let guard = state.vision_baselines.lock().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error("vision_baselines mutex poisoned")),
        )
    })?;
    let baselines: Vec<_> = guard.values().cloned().collect();
    Ok(Json(ApiResponse::success(BaselineListResponse {
        baselines,
    })))
}

// ============================================================================
// matches_isolated_render inputs: the durable baselines and in-situ captures
// (plan 2026-11-13-ui-bridge-matches-isolated-render-assertion, Phase 3)
// ============================================================================

/// Timeout for fetching an in-situ capture from a remote target.
const COMPONENT_CAPTURE_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How many in-situ captures one `vision/assert` fetches at once.
const COMPONENT_CAPTURE_FETCH_CONCURRENCY: usize = 4;

/// The most distinct components one `vision/assert` fetches an in-situ
/// capture for. A component past the bound is not fetched: its source reads
/// `over_limit` and its assertions answer `unknown{input_missing}`. Captures
/// the request supplies in `componentCaptures` are not counted.
pub(crate) const MAX_COMPONENT_CAPTURE_FETCHES: usize = 16;

/// Where a `matches_isolated_render` assertion's in-situ capture came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentCaptureSource {
    /// The request's `componentCaptures` carried it.
    Supplied,
    /// The runner fetched it from the request's target.
    Fetched,
    /// Neither: the assertion answers `unknown{input_missing}`, and
    /// `captureError` says why.
    Absent,
    /// Not fetched, because no baseline named for this component loaded: the
    /// assertion answers `unknown{input_missing}` for the baseline anyway.
    NotNeeded,
    /// Not fetched: past [`MAX_COMPONENT_CAPTURE_FETCHES`] for one request. The
    /// assertion answers `unknown{input_missing}`.
    OverLimit,
}

/// What the named baseline resolved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentBaselineStatus {
    Loaded,
    /// No baseline is stored under the name.
    NotRegistered,
    /// The name was refused or the file could not be read; `baselineError`
    /// says which.
    Unreadable,
}

/// Per `matches_isolated_render` assertion: what its two inputs resolved to.
/// An `unknown{input_missing}` verdict is explained here, never left to guess.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentInputReport {
    pub component: String,
    pub baseline: String,
    pub baseline_status: ComponentBaselineStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_error: Option<String>,
    pub capture: ComponentCaptureSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_error: Option<String>,
}

/// The `(component, baseline)` pairs of every `matches_isolated_render`
/// assertion, in request order, deduplicated.
fn isolated_render_pairs(assertions: &[qontinui_vision_core::Assertion]) -> Vec<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut pairs: Vec<(String, String)> = Vec::new();
    for a in assertions {
        if let qontinui_vision_core::Assertion::MatchesIsolatedRender {
            component,
            baseline,
            ..
        } = a
        {
            let pair = (component.to_string(), baseline.to_string());
            if seen.insert(pair.clone()) {
                pairs.push(pair);
            }
        }
    }
    pairs
}

/// The components some `matches_isolated_render` compares props for
/// (`compare_props: true`). Their in-situ capture is fetched with props: the
/// capture routes leave props out unless asked (`?props=true`).
fn components_needing_props(
    assertions: &[qontinui_vision_core::Assertion],
) -> std::collections::HashSet<String> {
    assertions
        .iter()
        .filter_map(|a| match a {
            qontinui_vision_core::Assertion::MatchesIsolatedRender {
                component,
                compare_props: true,
                ..
            } => Some(component.to_string()),
            _ => None,
        })
        .collect()
}

/// Load every baseline the pairs name from the durable store. A name with no
/// stored baseline is left out of the map, so the evaluator answers
/// `unknown{input_missing}` for it.
fn load_component_baselines(
    store: &super::component_baseline_store::ComponentBaselineStore,
    pairs: &[(String, String)],
) -> (
    std::collections::HashMap<String, qontinui_vision_core::ComponentBaseline>,
    std::collections::HashMap<String, (ComponentBaselineStatus, Option<String>)>,
) {
    let mut loaded = std::collections::HashMap::new();
    let mut status = std::collections::HashMap::new();
    for (_, name) in pairs {
        if status.contains_key(name) {
            continue;
        }
        let s = match store.get(name) {
            Ok(Some(b)) => {
                loaded.insert(name.clone(), b);
                (ComponentBaselineStatus::Loaded, None)
            }
            Ok(None) => (ComponentBaselineStatus::NotRegistered, None),
            Err(e) => (ComponentBaselineStatus::Unreadable, Some(e.to_string())),
        };
        status.insert(name.clone(), s);
    }
    (loaded, status)
}

/// Read a `ComponentCapture` out of a capture route's answer: the SDK's
/// `{success, data}` envelope, or the flat capture the runner's IPC layer and
/// a WebSocket wrapper return. The typed `component_capture_refused` refusal
/// (either shape) and any other `success:false` answer are errors.
fn capture_from_answer(
    answer: &serde_json::Value,
) -> Result<qontinui_vision_core::ComponentCapture, String> {
    if let Some(refusal) = super::misc::capture_refusal(answer) {
        return Err(refusal.describe());
    }
    if answer.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return Err(answer
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("capture failed")
            .to_string());
    }
    let Some(payload) = super::misc::capture_payload(answer) else {
        return Err(format!(
            "answer is not a ComponentCapture (no schemaVersion, root or nodes): {}",
            truncate_for_error(&answer.to_string())
        ));
    };
    serde_json::from_value(payload.clone()).map_err(|e| format!("capture did not parse: {e}"))
}

/// At most 200 characters of `text`, on a char boundary, for an error message.
fn truncate_for_error(text: &str) -> String {
    match text.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", text.get(..end).unwrap_or(text)),
        None => text.to_string(),
    }
}

/// Read at most `limit` bytes of `resp`'s body: a declared or streamed body
/// past the limit is an error, never buffered whole.
async fn read_body_capped(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if resp.content_length().is_some_and(|len| len > limit as u64) {
        return Err(format!("body is larger than {limit} bytes"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read body: {e}"))? {
        if body.len() + chunk.len() > limit {
            return Err(format!("body is larger than {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Fetch the in-situ capture from a registered phone's UI Bridge server at
/// `base_url`: signed when the phone requires pairing (the frame source's
/// [`crate::mcp::sdk_http::probe_device_client`]), the body read up to
/// [`VISION_FRAME_BODY_LIMIT`].
async fn fetch_device_capture(
    base_url: &str,
    component: &str,
    props: bool,
) -> Result<qontinui_vision_core::ComponentCapture, String> {
    let base = base_url.trim_end_matches('/');
    let url = format!(
        "{base}/ui-bridge{}",
        super::misc::capture_path("component", component, props)
    );
    let http = reqwest::Client::builder()
        .timeout(COMPONENT_CAPTURE_HTTP_TIMEOUT)
        .connect_timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| format!("build capture client: {e}"))?;
    let client = crate::mcp::sdk_http::probe_device_client(base, http)
        .await
        .map_err(|e| format!("capture at {url}: {e}"))?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("capture request to {url}: {e}"))?;
    let status = resp.status();
    let bytes = read_body_capped(resp, VISION_FRAME_BODY_LIMIT)
        .await
        .map_err(|e| format!("capture {url} (HTTP {status}): {e}"))?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("capture {url} answered HTTP {status} with a non-JSON body: {e}"))?;
    device_capture_answer(status, &body).map_err(|e| format!("{url} (HTTP {status}): {e}"))
}

/// A device's capture answer at `status`: the typed refusal names its reason
/// at any status; any other non-2xx answer is an error naming the status; a
/// 2xx answer must be capture-shaped ([`capture_from_answer`]).
fn device_capture_answer(
    status: reqwest::StatusCode,
    body: &serde_json::Value,
) -> Result<qontinui_vision_core::ComponentCapture, String> {
    if let Some(refusal) = super::misc::capture_refusal(body) {
        return Err(refusal.describe());
    }
    if !status.is_success() {
        return Err(format!(
            "capture route answered HTTP {status}: {}",
            truncate_for_error(&body.to_string())
        ));
    }
    capture_from_answer(body)
}

/// Fetch the in-situ capture of `component` (with the owning component's
/// scrubbed props only when `props`) from where the request points:
///
/// - no `target`: the runner's own webview over IPC, the same frontend handler
///   `GET /ui-bridge/control/component/{id}/capture` reaches;
/// - a registered phone: its UI Bridge capture route, signed when it requires
///   pairing ([`fetch_device_capture`]);
/// - a live registered app: `getComponentCapture` through the app dispatcher,
///   which picks the app's transport — an HTTP app's capture route, or a
///   WebSocket wrapper's relay (a Storybook page under `ui-bridge-inject` has
///   a page URL and no capture route of its own).
///
/// A typed `component_capture_refused` refusal on any of them is an error
/// naming its reason, never a capture.
async fn fetch_component_capture(
    state: &Arc<ApiState>,
    target: Option<&str>,
    component: &str,
    props: bool,
) -> Result<qontinui_vision_core::ComponentCapture, String> {
    let Some(target) = target else {
        let answer = super::ui_bridge_request_sync(
            state,
            "get_component_capture",
            serde_json::json!({ "params": { "id": component, "props": props } }),
        )
        .await?;
        return capture_from_answer(&answer);
    };
    if let Some(url) = state
        .physical_device_registry
        .get_active_proxy_url(target)
        .await
    {
        return fetch_device_capture(&url, component, props).await;
    }
    if state.app_registry.get_live(target).await.is_none() {
        return Err(format!(
            "target '{target}' is neither a registered device nor a live app, so no \
             capture route was reachable"
        ));
    }
    match crate::mcp::sdk_client::dispatch_app_request_by_id_typed(
        state,
        target,
        "getComponentCapture",
        serde_json::json!({ "id": component, "props": props }),
        reqwest::Method::GET,
        // Spelled out rather than `misc::capture_path`, so the route reader
        // (`sdk_http_arm_routes`) checks it against UI_BRIDGE_ROUTES.
        &format!(
            "/control/component/{}/capture{}",
            urlencoding::encode(component),
            if props { "?props=true" } else { "" }
        ),
        None,
    )
    .await
    {
        Ok(answer) => capture_from_answer(&answer),
        Err(e) => Err(match super::misc::capture_refusal_from_dispatch(&e) {
            Some(refusal) => refusal.describe(),
            None => format!(
                "capture from app '{target}': {}",
                crate::mcp::sdk_client::dispatch_err_message(&e)
            ),
        }),
    }
}

/// Which components to fetch an in-situ capture for, and what every other
/// component's capture source is. A component is fetched only when the request
/// did not supply its capture, some baseline named for it loaded, and it is
/// among the first [`MAX_COMPONENT_CAPTURE_FETCHES`] such components in
/// request order.
fn plan_capture_fetches(
    pairs: &[(String, String)],
    supplied: &std::collections::HashMap<String, qontinui_vision_core::ComponentCapture>,
    baselines: &std::collections::HashMap<String, qontinui_vision_core::ComponentBaseline>,
) -> (
    Vec<String>,
    std::collections::HashMap<String, (ComponentCaptureSource, Option<String>)>,
) {
    let mut fetch: Vec<String> = Vec::new();
    let mut settled = std::collections::HashMap::new();
    // One pass each, in request order: the distinct components, and the ones
    // some loaded baseline needs.
    let mut seen = std::collections::HashSet::new();
    let components: Vec<&String> = pairs
        .iter()
        .map(|(component, _)| component)
        .filter(|component| seen.insert(*component))
        .collect();
    let needed_by_a_baseline: std::collections::HashSet<&String> = pairs
        .iter()
        .filter(|(_, baseline)| baselines.contains_key(baseline))
        .map(|(component, _)| component)
        .collect();
    for component in components {
        if supplied.contains_key(component) {
            settled.insert(component.clone(), (ComponentCaptureSource::Supplied, None));
            continue;
        }
        let needed = needed_by_a_baseline.contains(component);
        if !needed {
            settled.insert(
                component.clone(),
                (
                    ComponentCaptureSource::NotNeeded,
                    Some("not fetched: no baseline named for this component loaded".to_string()),
                ),
            );
        } else if fetch.len() >= MAX_COMPONENT_CAPTURE_FETCHES {
            settled.insert(
                component.clone(),
                (
                    ComponentCaptureSource::OverLimit,
                    Some(format!(
                        "not fetched: one request fetches at most \
                         {MAX_COMPONENT_CAPTURE_FETCHES} component captures"
                    )),
                ),
            );
        } else {
            fetch.push(component.clone());
        }
    }
    (fetch, settled)
}

/// Resolve both inputs of every `matches_isolated_render` assertion: the
/// named baselines from the durable store, and the in-situ captures from the
/// request's `componentCaptures` or, for a component it does not carry and
/// that some loaded baseline needs, a fetch from the request's target
/// ([`plan_capture_fetches`]; at most [`COMPONENT_CAPTURE_FETCH_CONCURRENCY`]
/// at once).
async fn gather_component_inputs(
    state: &Arc<ApiState>,
    assertions: &[qontinui_vision_core::Assertion],
    supplied: Option<std::collections::HashMap<String, qontinui_vision_core::ComponentCapture>>,
    target: Option<&str>,
) -> GatheredComponentInputs {
    gather_component_inputs_with(
        state.vision_component_baselines.clone(),
        assertions,
        supplied,
        move |component: String, props: bool| async move {
            fetch_component_capture(state, target, &component, props).await
        },
    )
    .await
}

/// What [`gather_component_inputs`] resolved: the loaded baselines, the
/// in-situ captures, and one report per `(component, baseline)` pair. Both maps
/// are `None` when the request has no `matches_isolated_render`.
type GatheredComponentInputs = (
    Option<std::collections::HashMap<String, qontinui_vision_core::ComponentBaseline>>,
    Option<std::collections::HashMap<String, qontinui_vision_core::ComponentCapture>>,
    Vec<ComponentInputReport>,
);

/// [`gather_component_inputs`] over a store and a capture fetcher, so a test
/// drives it with no `ApiState` and no network.
async fn gather_component_inputs_with<F, Fut>(
    store: Arc<super::component_baseline_store::ComponentBaselineStore>,
    assertions: &[qontinui_vision_core::Assertion],
    supplied: Option<std::collections::HashMap<String, qontinui_vision_core::ComponentCapture>>,
    fetch: F,
) -> GatheredComponentInputs
where
    F: Fn(String, bool) -> Fut,
    Fut: std::future::Future<Output = Result<qontinui_vision_core::ComponentCapture, String>>,
{
    use futures::stream::StreamExt;

    let pairs = isolated_render_pairs(assertions);
    if pairs.is_empty() {
        return (None, None, Vec::new());
    }
    let wants_props = components_needing_props(assertions);
    let lookup_pairs = pairs.clone();
    let (baselines, baseline_status) =
        qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
            load_component_baselines(&store, &lookup_pairs)
        })
        .await
        .unwrap_or_else(|e| {
            let err = format!("baseline store read task failed: {e}");
            let status = pairs
                .iter()
                .map(|(_, b)| {
                    (
                        b.clone(),
                        (ComponentBaselineStatus::Unreadable, Some(err.clone())),
                    )
                })
                .collect();
            (std::collections::HashMap::new(), status)
        });

    let mut captures = supplied.unwrap_or_default();
    let (to_fetch, mut capture_status) = plan_capture_fetches(&pairs, &captures, &baselines);
    let fetched: Vec<_> = futures::stream::iter(to_fetch)
        .map(|component| {
            let props = wants_props.contains(&component);
            let fetching = fetch(component.clone(), props);
            async move { (component, fetching.await) }
        })
        .buffer_unordered(COMPONENT_CAPTURE_FETCH_CONCURRENCY)
        .collect()
        .await;
    for (component, result) in fetched {
        let s = match result {
            Ok(c) => {
                captures.insert(component.clone(), c);
                (ComponentCaptureSource::Fetched, None)
            }
            Err(e) => (ComponentCaptureSource::Absent, Some(e)),
        };
        capture_status.insert(component, s);
    }

    let reports = pairs
        .iter()
        .map(|(component, baseline)| {
            let (b_status, b_err) = baseline_status
                .get(baseline)
                .cloned()
                .unwrap_or((ComponentBaselineStatus::NotRegistered, None));
            let (c_src, c_err) = capture_status
                .get(component)
                .cloned()
                .unwrap_or((ComponentCaptureSource::Absent, None));
            ComponentInputReport {
                component: component.clone(),
                baseline: baseline.clone(),
                baseline_status: b_status,
                baseline_error: b_err,
                capture: c_src,
                capture_error: c_err,
            }
        })
        .collect();
    (Some(baselines), Some(captures), reports)
}

/// `POST /ui-bridge/vision/component-baseline` body.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentBaselineRequest {
    /// Conventionally `<story-id>@<sha>`. At most 256 bytes, no control
    /// characters; never used as a path.
    pub name: String,
    #[serde(default)]
    pub story_id: Option<String>,
    #[serde(default)]
    pub source_sha: Option<String>,
    /// The SDK's `control/component/:id/capture` (or element) answer for the
    /// isolated render.
    pub capture: qontinui_vision_core::ComponentCapture,
}

impl RequestHints for ComponentBaselineRequest {
    fn shape_error_suggestions() -> Option<Vec<String>> {
        Some(vec![
            "Required: `name` (string, <= 256 bytes, no control characters; conventionally \
             `<story-id>@<sha>`) and `capture` (the ComponentCapture the SDK's \
             `GET /control/component/:id/capture` answered for the isolated render). \
             Optional: `storyId`, `sourceSha`."
                .to_string(),
        ])
    }
}

/// `GET /ui-bridge/vision/component-baseline?name=` query.
#[derive(Debug, Deserialize)]
pub struct ComponentBaselineQuery {
    pub name: String,
}

/// A caller-side component-baseline refusal (bad name, nothing stored under
/// the name): typed `INVALID_REQUEST` whose next action is `fix_request`.
fn component_baseline_request_error(message: String) -> Json<ApiResponse<()>> {
    let detail = super::UiBridgeError {
        code: super::types::UiBridgeErrorCode::InvalidRequest,
        message,
        recovery: Some(qontinui_types::refusal::NextAction::new(
            qontinui_types::refusal::NextActionKind::FixRequest,
        )),
        context: None,
    };
    Json(api_error_detailed(detail.message.clone(), detail))
}

/// A runner-side component-baseline failure (store I/O, a panicked blocking
/// task): typed `INTERNAL_ERROR`.
fn component_baseline_internal_error(message: String) -> (StatusCode, Json<ApiResponse<()>>) {
    let detail = super::UiBridgeError::internal(message);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(api_error_detailed(detail.message.clone(), detail)),
    )
}

fn component_store_error(
    e: super::component_baseline_store::StoreError,
) -> (StatusCode, Json<ApiResponse<()>>) {
    use super::component_baseline_store::StoreError;
    match e {
        StoreError::InvalidName(r) => (
            StatusCode::BAD_REQUEST,
            component_baseline_request_error(r.to_string()),
        ),
        StoreError::Io(msg) => {
            component_baseline_internal_error(format!("component baseline store: {msg}"))
        }
    }
}

/// `POST /ui-bridge/vision/component-baseline` — store a component baseline
/// durably under its name (replacing any earlier one). Read back by
/// `matches_isolated_render` in `vision/assert`, and it survives a restart.
async fn vision_component_baseline_store_handler(
    State(baselines): State<super::component_baseline_store::ComponentBaselines>,
    UiBridgeJson(req): UiBridgeJson<ComponentBaselineRequest>,
) -> Result<
    Json<ApiResponse<super::component_baseline_store::ComponentBaselineSummary>>,
    (StatusCode, Json<ApiResponse<()>>),
> {
    let baseline = qontinui_vision_core::ComponentBaseline {
        name: req.name,
        story_id: req.story_id,
        source_sha: req.source_sha,
        captured_at: Some(chrono::Utc::now()),
        capture: req.capture,
    };
    let store = baselines.0.clone();
    let summary = super::component_baseline_store::ComponentBaselineSummary::from(&baseline);
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || store.put(&baseline))
        .await
        .map_err(|e| {
            component_baseline_internal_error(format!("component baseline write task: {e}"))
        })?
        .map_err(component_store_error)?;
    info!(
        "vision/component-baseline: stored '{}' ({} nodes)",
        summary.name, summary.node_count
    );
    Ok(Json(ApiResponse::success(summary)))
}

/// `GET /ui-bridge/vision/component-baseline?name=<name>` — read one stored
/// baseline whole. A query parameter, not a path segment, because names
/// contain `/`. 404 when none is stored under the name.
async fn vision_component_baseline_get_handler(
    State(baselines): State<super::component_baseline_store::ComponentBaselines>,
    Query(q): Query<ComponentBaselineQuery>,
) -> Result<
    Json<ApiResponse<qontinui_vision_core::ComponentBaseline>>,
    (StatusCode, Json<ApiResponse<()>>),
> {
    let store = baselines.0.clone();
    let name = q.name.clone();
    let found =
        qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || store.get(&name))
            .await
            .map_err(|e| {
                component_baseline_internal_error(format!("component baseline read task: {e}"))
            })?
            .map_err(component_store_error)?;
    match found {
        Some(b) => Ok(Json(ApiResponse::success(b))),
        None => Err((
            StatusCode::NOT_FOUND,
            component_baseline_request_error(format!(
                "no component baseline is stored under '{}'",
                q.name
            )),
        )),
    }
}

/// `GET /ui-bridge/vision/component-baselines` — list the stored baselines
/// (provenance only, no capture bodies) plus any file that could not be read.
async fn vision_component_baselines_list_handler(
    State(baselines): State<super::component_baseline_store::ComponentBaselines>,
) -> Result<
    Json<ApiResponse<super::component_baseline_store::ComponentBaselineListing>>,
    (StatusCode, Json<ApiResponse<()>>),
> {
    let store = baselines.0.clone();
    let listing =
        qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || store.list())
            .await
            .map_err(|e| {
                component_baseline_internal_error(format!("component baseline list task: {e}"))
            })?
            .map_err(component_store_error)?;
    Ok(Json(ApiResponse::success(listing)))
}

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/ui-bridge/vision/capture", post(vision_capture_handler))
        .route("/ui-bridge/vision/annotate", post(vision_annotate_handler))
        .route("/ui-bridge/vision/diff", post(vision_diff_handler))
        .route("/ui-bridge/vision/raw", post(vision_raw_handler))
        .route("/ui-bridge/vision/extract", post(vision_extract_handler))
        .route("/ui-bridge/vision/describe", post(vision_describe_handler))
        // A base64 frame B rides in these two bodies: past axum's 2 MiB default,
        // for the requesters that may send one — everyone else stays at 2 MiB,
        // enforced before the body is buffered.
        .route(
            "/ui-bridge/vision/analyze",
            post(vision_analyze_handler)
                .layer(DefaultBodyLimit::max(VISION_FRAME_BODY_LIMIT))
                .layer(axum::middleware::from_fn(limit_untrusted_vision_body)),
        )
        .route(
            "/ui-bridge/vision/assert",
            post(vision_assert_handler)
                .layer(DefaultBodyLimit::max(VISION_FRAME_BODY_LIMIT))
                .layer(axum::middleware::from_fn(limit_untrusted_vision_body)),
        )
        .route("/ui-bridge/vision/baseline", post(vision_baseline_handler))
        // A baseline carries a whole capture (up to the SDK's node cap), so it
        // takes the assert route's limit, under the same untrusted cap.
        .route(
            "/ui-bridge/vision/component-baseline",
            post(vision_component_baseline_store_handler)
                .layer(DefaultBodyLimit::max(VISION_FRAME_BODY_LIMIT))
                .layer(axum::middleware::from_fn(limit_untrusted_vision_body))
                .get(vision_component_baseline_get_handler),
        )
        .route(
            "/ui-bridge/vision/component-baselines",
            get(vision_component_baselines_list_handler),
        )
        .route(
            "/ui-bridge/vision/baselines",
            get(vision_baselines_list_handler),
        )
        .route(
            "/ui-bridge/vision/cache/{sha256}",
            get(vision_cache_get_handler),
        )
        .route("/ui-bridge/vision/health", get(vision_health_handler))
        .route(
            "/ui-bridge/vision/mutation-occurred",
            post(vision_mutation_occurred_handler),
        )
}

pub fn route_entries() -> &'static [(&'static str, &'static str)] {
    &[
        ("POST", "/ui-bridge/vision/capture"),
        ("POST", "/ui-bridge/vision/annotate"),
        ("POST", "/ui-bridge/vision/diff"),
        ("POST", "/ui-bridge/vision/raw"),
        ("POST", "/ui-bridge/vision/extract"),
        ("POST", "/ui-bridge/vision/describe"),
        ("POST", "/ui-bridge/vision/analyze"),
        ("POST", "/ui-bridge/vision/assert"),
        ("POST", "/ui-bridge/vision/baseline"),
        ("GET", "/ui-bridge/vision/baselines"),
        ("POST", "/ui-bridge/vision/component-baseline"),
        ("GET", "/ui-bridge/vision/component-baseline"),
        ("GET", "/ui-bridge/vision/component-baselines"),
        ("GET", "/ui-bridge/vision/cache/{sha256}"),
        ("GET", "/ui-bridge/vision/health"),
        ("POST", "/ui-bridge/vision/mutation-occurred"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire name of every `Assertion` variant. No `_` arm, on purpose: a
    /// new variant fails the build here, beside [`ASSERTION_WIRE_NAMES`].
    fn assertion_wire_name(a: &qontinui_vision_core::Assertion) -> &'static str {
        use qontinui_vision_core::Assertion as A;
        match a {
            A::NoOverlap { .. } => "no_overlap",
            A::ElementAbove { .. } => "element_above",
            A::ContainsText { .. } => "contains_text",
            A::TextFitsContainer { .. } => "text_fits_container",
            A::AlignedHorizontally { .. } => "aligned_horizontally",
            A::AlignedVertically { .. } => "aligned_vertically",
            A::ColorWithin { .. } => "color_within",
            A::TypographyConsistent { .. } => "typography_consistent",
            A::NoLayoutShiftSince { .. } => "no_layout_shift_since",
            A::NoClipping { .. } => "no_clipping",
            A::AnimationSettled { .. } => "animation_settled",
            A::ContrastMeetsWcag { .. } => "contrast_meets_wcag",
            A::ImagePaletteWithin { .. } => "image_palette_within",
            A::NoNearDuplicateImages { .. } => "no_near_duplicate_images",
            A::NoPlaceholderImages { .. } => "no_placeholder_images",
            A::ImageFocalVisible { .. } => "image_focal_visible",
            A::TransparentImageLegible { .. } => "transparent_image_legible",
            A::SalienceOrder { .. } => "salience_order",
            A::ImageSharpnessAtLeast { .. } => "image_sharpness_at_least",
            A::ImageBlockinessWithin { .. } => "image_blockiness_within",
            A::ImageLoaded { .. } => "image_loaded",
            A::ImageResolutionSufficient { .. } => "image_resolution_sufficient",
            A::ImageNotDistorted { .. } => "image_not_distorted",
            A::ImageDimsReserved { .. } => "image_dims_reserved",
            A::LcpImagePrioritized { .. } => "lcp_image_prioritized",
            A::ImageHasTextAlternative { .. } => "image_has_text_alternative",
            A::ImageNotOversized { .. } => "image_not_oversized",
            A::ImageWeightWithin { .. } => "image_weight_within",
            A::OffscreenImageLazy { .. } => "offscreen_image_lazy",
            A::NoDuplicateImages { .. } => "no_duplicate_images",
            A::SettledWithin { .. } => "settled_within",
            A::StateEnteredWithin { .. } => "state_entered_within",
            A::TextOverImageContrast { .. } => "text_over_image_contrast",
            A::MatchesIsolatedRender { .. } => "matches_isolated_render",
        }
    }

    /// Every name [`assertion_wire_name`] returns, in its arm order. Keep the
    /// two together: an arm added there belongs here too.
    const ASSERTION_WIRE_NAMES: [&str; 34] = [
        "no_overlap",
        "element_above",
        "contains_text",
        "text_fits_container",
        "aligned_horizontally",
        "aligned_vertically",
        "color_within",
        "typography_consistent",
        "no_layout_shift_since",
        "no_clipping",
        "animation_settled",
        "contrast_meets_wcag",
        "image_palette_within",
        "no_near_duplicate_images",
        "no_placeholder_images",
        "image_focal_visible",
        "transparent_image_legible",
        "salience_order",
        "image_sharpness_at_least",
        "image_blockiness_within",
        "image_loaded",
        "image_resolution_sufficient",
        "image_not_distorted",
        "image_dims_reserved",
        "lcp_image_prioritized",
        "image_has_text_alternative",
        "image_not_oversized",
        "image_weight_within",
        "offscreen_image_lazy",
        "no_duplicate_images",
        "settled_within",
        "state_entered_within",
        "text_over_image_contrast",
        "matches_isolated_render",
    ];

    /// One parsed instance of every assertion type, from the wire form a
    /// caller writes — so a linked vision-core that lacks a type fails here
    /// rather than 422-ing a caller the hint invited to send it.
    fn assertion_samples() -> Vec<qontinui_vision_core::Assertion> {
        serde_json::from_str(
            r#"[
                {"type":"no_overlap","elements":["a","b"]},
                {"type":"element_above","elements":["a","b"]},
                {"type":"contains_text","target":{"element":"a"},"text":"Save"},
                {"type":"text_fits_container","element":"a"},
                {"type":"aligned_horizontally","elements":["a","b"]},
                {"type":"aligned_vertically","elements":["a","b"]},
                {"type":"color_within","element":"a","expected":{"r":1,"g":2,"b":3},"delta_e_max":2.0},
                {"type":"typography_consistent","elements":["a","b"],"dimensions":["font_size"]},
                {"type":"no_layout_shift_since","baseline":"b0"},
                {"type":"no_clipping"},
                {"type":"animation_settled","settle_frames":3},
                {"type":"contrast_meets_wcag","element":"a"},
                {"type":"image_palette_within","element":"hero","palette":[{"r":10,"g":20,"b":30}],
                 "max_delta_e":10.0,"min_coverage":0.6},
                {"type":"no_near_duplicate_images","max_hamming":6},
                {"type":"no_placeholder_images"},
                {"type":"image_focal_visible","element":"hero",
                 "focal":{"x":0.25,"y":0.25,"width":0.5,"height":0.5}},
                {"type":"transparent_image_legible","element":"logo","min_ratio":3.0},
                {"type":"salience_order","cta_id":"cta"},
                {"type":"image_sharpness_at_least","element":"hero","min_sharpness":50.0},
                {"type":"image_blockiness_within","element":"hero","max_blockiness":1.5},
                {"type":"image_loaded"},
                {"type":"image_resolution_sufficient","element":"hero","min_effective":1.0},
                {"type":"image_not_distorted","max_aspect_delta":0.05},
                {"type":"image_dims_reserved"},
                {"type":"lcp_image_prioritized"},
                {"type":"image_has_text_alternative"},
                {"type":"image_not_oversized","max_effective":2.0},
                {"type":"image_weight_within","max_bytes":512000},
                {"type":"offscreen_image_lazy"},
                {"type":"no_duplicate_images"},
                {"type":"settled_within","ms":500},
                {"type":"state_entered_within","state":"checkout","ms":500},
                {"type":"text_over_image_contrast","min_ratio":4.5,"percentile":5.0},
                {"type":"matches_isolated_render","component":"c","baseline":"b"}
            ]"#,
        )
        .expect("every advertised assertion type must parse against the linked vision-core")
    }

    /// No `_` arm: a new `Analyzer` variant fails this test build until it
    /// is given an arm here, beside [`ANALYZER_WIRE_NAMES`].
    fn analyzer_wire_name(a: qontinui_vision_core::Analyzer) -> &'static str {
        use qontinui_vision_core::Analyzer as A;
        match a {
            A::Layout => "layout",
            A::Typography => "typography",
            A::Color => "color",
            A::Dynamic => "dynamic",
            A::Elements => "elements",
            A::Image => "image",
        }
    }

    /// Every name [`analyzer_wire_name`] returns, in its arm order. Keep the
    /// two together: an arm added there belongs here too.
    const ANALYZER_WIRE_NAMES: [&str; 6] = [
        "layout",
        "typography",
        "color",
        "dynamic",
        "elements",
        "image",
    ];

    /// The `/vision/analyze` 422 hint advertises the analyzer vocabulary the
    /// same way the assert hint does, and drifts the same way: `image` (image
    /// plan Phase 15) was added to vision-core while this list stayed at
    /// five. [`analyzer_wire_name`]'s missing `_` arm forces a new variant
    /// to be named beside [`ANALYZER_WIRE_NAMES`], which must equal the
    /// advertised list; every name must parse as an `Analyzer` of the crate
    /// this runner links and map back to itself through the match and
    /// through vision-core's own `name()`. An arm added without its name in
    /// the array is not detectable at runtime (nothing enumerates the enum).
    #[test]
    fn analyze_request_hint_advertises_every_analyzer() {
        const EXPECTED: [&str; 6] = [
            "layout",
            "typography",
            "color",
            "dynamic",
            "elements",
            "image",
        ];

        let data = <AnalyzeRequest as RequestHints>::shape_error_data()
            .expect("AnalyzeRequest must advertise shape_error_data");
        let advertised: Vec<&str> = data["allowedAnalyzers"]
            .as_array()
            .expect("allowedAnalyzers must be an array")
            .iter()
            .map(|t| t.as_str().expect("each analyzer is a string"))
            .collect();
        assert_eq!(
            advertised,
            EXPECTED.as_slice(),
            "allowedAnalyzers drifted from vision-core's Analyzer enum"
        );
        assert_eq!(
            ANALYZER_WIRE_NAMES, EXPECTED,
            "ANALYZER_WIRE_NAMES (beside the exhaustive match) drifted from EXPECTED"
        );

        for name in ANALYZER_WIRE_NAMES {
            let parsed: qontinui_vision_core::Analyzer =
                serde_json::from_value(serde_json::json!(name))
                    .unwrap_or_else(|e| panic!("`{name}` must parse as an Analyzer: {e}"));
            assert_eq!(parsed.name(), name);
            assert_eq!(analyzer_wire_name(parsed), name);
        }

        let prose = <AnalyzeRequest as RequestHints>::shape_error_suggestions()
            .expect("AnalyzeRequest must advertise shape_error_suggestions")
            .join(" ");
        for name in EXPECTED {
            assert!(
                prose.contains(&format!("\"{name}\"")),
                "the prose hint omits `{name}`: {prose}"
            );
        }
    }

    /// `AnalyzeResponse::of` must forward the image analyzer's values. They
    /// are its whole output — its findings are Info only — so a projection
    /// that dropped them would answer `degraded`/`checked` with the
    /// measurements computed and silently discarded. Through the REAL
    /// analyzer, so the record is the one vision-core actually builds.
    #[test]
    fn analyze_response_forwards_image_values() {
        let frame = Frame::from_rgba(
            RgbaImage::from_pixel(16, 12, image::Rgba([200, 40, 40, 255])),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Window,
                scale_factor: 1.0,
                captured_at: chrono::Utc::now(),
                capture_backend: Some(qontinui_vision_core::CaptureBackend::MonitorCrop),
            },
        );
        let result = qontinui_vision_core::analyzers::run(
            qontinui_vision_core::Analyzer::Image,
            &qontinui_vision_core::AnalyzeInput {
                frame: Some(&frame),
                snapshot: None,
                prior_frame: None,
                text_hidden_frame: None,
                text_hidden_ids: None,
            },
        );
        let expected = serde_json::to_value(
            result
                .image_values
                .as_ref()
                .expect("an image run with a frame carries image_values"),
        )
        .expect("serialize image values");

        let v = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Image,
            result,
            Some(&frame),
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        assert_eq!(v["analyzer"], "image");
        assert_eq!(
            v["imageValues"], expected,
            "imageValues must reach the analyze wire verbatim"
        );
        assert!(
            v["imageValues"]["page"].is_object(),
            "the page-level values must be on the wire: {v}"
        );

        // And it is absent, not null, for an analyzer that measures none.
        let layout = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Layout,
            qontinui_vision_core::AnalyzerResult::checked(None, vec![]),
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");
        assert!(
            layout.get("imageValues").is_none(),
            "imageValues must be omitted when the analyzer measured none: {layout}"
        );
    }

    /// The `/vision/assert` 422 hint is the only place the assertion DSL's
    /// vocabulary is advertised to a caller, and it is a hand-maintained
    /// duplicate of `qontinui_vision_core::assertions::Assertion` rather than
    /// a derivation of it — the enum has no `strum`-style variant iterator.
    /// Adding `element_above` (U3) took the list from 11 to 12, and the L1
    /// image assertions (image plan Phase 15) from 12 to 20, the timeline
    /// assertions (plan 2026-09-20 Phase 4) to 22, and
    /// `text_over_image_contrast` (image plan Phase 16) to 23, and the L0 image
    /// assertions (image plan Phase 8) to 33, and
    /// `matches_isolated_render` (plan 2026-11-13) to 34; without a pin,
    /// a variant added upstream stays undiscoverable while
    /// `evaluate_assertion` (which is variant-agnostic) handles it fine.
    ///
    /// What ties the list to the enum, and how far: [`assertion_wire_name`]
    /// has no `_` arm, so a variant vision-core adds fails this test build
    /// until it is given an arm there — beside [`ASSERTION_WIRE_NAMES`], which
    /// this test holds equal to `EXPECTED` and to the names the parsed
    /// samples map to. Nothing can enumerate the enum's variants at runtime,
    /// so an arm added WITHOUT its name in that array is caught only if a
    /// sample of it is added too; the compile error is what puts the author
    /// next to both.
    ///
    /// The prose hint and the structured array are ALSO two separate copies of
    /// the same list, so both are checked here.
    #[test]
    fn assert_request_hint_advertises_the_full_assertion_vocabulary() {
        const EXPECTED: [&str; 34] = [
            "no_overlap",
            "element_above",
            "contains_text",
            "text_fits_container",
            "aligned_horizontally",
            "aligned_vertically",
            "color_within",
            "typography_consistent",
            "no_layout_shift_since",
            "no_clipping",
            "animation_settled",
            "contrast_meets_wcag",
            "image_palette_within",
            "no_near_duplicate_images",
            "no_placeholder_images",
            "image_focal_visible",
            "transparent_image_legible",
            "salience_order",
            "image_sharpness_at_least",
            "image_blockiness_within",
            "image_loaded",
            "image_resolution_sufficient",
            "image_not_distorted",
            "image_dims_reserved",
            "lcp_image_prioritized",
            "image_has_text_alternative",
            "image_not_oversized",
            "image_weight_within",
            "offscreen_image_lazy",
            "no_duplicate_images",
            "settled_within",
            "state_entered_within",
            "text_over_image_contrast",
            "matches_isolated_render",
        ];

        // The names the exhaustive match knows are the advertised ones.
        assert_eq!(
            ASSERTION_WIRE_NAMES, EXPECTED,
            "ASSERTION_WIRE_NAMES (beside the exhaustive match) drifted from EXPECTED"
        );
        // One sample per name, each mapping through the match to that name and
        // round-tripping through the linked crate's serde as that variant.
        let sampled: Vec<&str> = assertion_samples()
            .iter()
            .map(|sample| {
                let name = assertion_wire_name(sample);
                let wire = serde_json::to_value(sample).expect("serialize assertion");
                assert_eq!(wire["type"], name, "wire tag of {sample:?}");
                name
            })
            .collect();
        assert_eq!(
            sampled,
            ASSERTION_WIRE_NAMES.as_slice(),
            "one sample per wire name, in order"
        );

        let data = <AssertRequest as RequestHints>::shape_error_data()
            .expect("AssertRequest must advertise shape_error_data");
        let advertised: Vec<&str> = data["allowedAssertionTypes"]
            .as_array()
            .expect("allowedAssertionTypes must be an array")
            .iter()
            .map(|t| t.as_str().expect("each allowed type is a string"))
            .collect();
        assert_eq!(
            advertised,
            EXPECTED.as_slice(),
            "allowedAssertionTypes drifted from the vision-core DSL"
        );

        let prose = <AssertRequest as RequestHints>::shape_error_suggestions()
            .expect("AssertRequest must advertise shape_error_suggestions")
            .join(" ");
        for wire_name in EXPECTED {
            assert!(
                prose.contains(wire_name),
                "the prose hint omits `{wire_name}`: {prose}"
            );
        }
    }

    /// The vocabulary above is only honest if the crate this runner actually
    /// compiles against can parse it. `qontinui-vision-core` is a sibling PATH
    /// dependency, so a stale checkout would advertise `element_above` and then
    /// 422 on it.
    #[test]
    fn element_above_assertion_parses_against_the_linked_vision_core() {
        let req: AssertRequest = serde_json::from_str(
            r#"{"assertions":[
                {"type":"element_above","elements":["title-bar-dropdown","prompts-panel"]},
                {"type":"element_above","elements":["a","b"],"require_overlap":false}
            ]}"#,
        )
        .expect("element_above must parse against the linked vision-core");
        assert_eq!(req.assertions.len(), 2);
        match &req.assertions[0] {
            qontinui_vision_core::Assertion::ElementAbove {
                elements,
                require_overlap,
            } => {
                assert_eq!(elements[0], "title-bar-dropdown");
                assert_eq!(elements[1], "prompts-panel");
                assert!(*require_overlap, "require_overlap must default to true");
            }
            other => panic!("wrong variant: {other:?}"),
        }
        match &req.assertions[1] {
            qontinui_vision_core::Assertion::ElementAbove {
                require_overlap, ..
            } => assert!(!require_overlap),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// R4: the cache-HIT branch of `vision_capture_handler` (the early
    /// `return Ok(CaptureResponse { ... capture_backend: None })`) leaves the
    /// originating backend unknown — the cached image carries no provenance.
    /// This asserts (a) a cache-hit-shaped `CaptureResponse` has
    /// `capture_backend == None`, and (b) the serialized JSON OMITS the
    /// `captureBackend` key entirely (the field is
    /// `skip_serializing_if = "Option::is_none"`), so SDK clients never see a
    /// `null`/dangling backend field on a cache hit.
    #[test]
    fn cache_hit_capture_response_omits_capture_backend() {
        // Mirror exactly the struct the cache-HIT branch builds: every field
        // populated from the cache entry, `capture_backend: None`.
        let resp = CaptureResponse {
            url: "/ui-bridge/vision/cache/deadbeef".to_string(),
            base64: None,
            sha256: "deadbeef".to_string(),
            width: 1280,
            height: 720,
            bytes: 4096,
            format: "jpeg".to_string(),
            contract: "claude_vision_v1".to_string(),
            // Cache hit: backend provenance is unavailable.
            capture_backend: None,
        };

        // (a) The cache-hit branch sets capture_backend to None.
        assert!(
            resp.capture_backend.is_none(),
            "cache-hit CaptureResponse must have capture_backend == None"
        );

        // (b) Serialized output must omit captureBackend (serde skip).
        let v = serde_json::to_value(&resp).expect("serialize CaptureResponse");
        let obj = v
            .as_object()
            .expect("CaptureResponse serializes to a JSON object");
        assert!(
            !obj.contains_key("captureBackend"),
            "captureBackend key must be omitted on a cache hit (skip_serializing_if), got: {v}"
        );

        // Sanity: a populated backend DOES serialize the camelCase key, proving
        // the omission above is the skip-on-None path, not a rename typo.
        let with_backend = CaptureResponse {
            capture_backend: Some("MonitorCrop".to_string()),
            ..resp
        };
        let v2 = serde_json::to_value(&with_backend).expect("serialize");
        assert_eq!(
            v2.get("captureBackend").and_then(|b| b.as_str()),
            Some("MonitorCrop"),
            "captureBackend must serialize as camelCase when Some"
        );
    }

    /// Regression: the GET-by-sha handler must scan the SAME absolute root the
    /// writer (`VisionCache::put`) uses (`VisionCache::root()`), not a
    /// CWD-relative directory name. Before the fix, the reader resolved a
    /// bare relative path against the process CWD (≠ runner root), so every
    /// GET-by-sha 404'd with "cache empty" even though the file existed under the
    /// absolute cache root. `find_cache_file` driven by `cache.root()` finds it.
    #[test]
    fn cache_file_found_under_vision_cache_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cache = qontinui_vision_core::VisionCache::new(tmp.path(), 8 * 1024 * 1024)
            .expect("create cache");
        // The cache root is absolute — the property the reader now relies on to
        // stay independent of the process CWD.
        assert!(
            cache.root().is_absolute(),
            "VisionCache root must be absolute so the reader is CWD-independent"
        );
        let key = [0x11u8; 32];
        let hit = cache.put(&key, b"fake-jpeg-bytes", "jpeg").expect("put");

        // Driven by the cache's own root, the handler's lookup finds the file.
        let found = find_cache_file(cache.root(), &hit.sha256_hex)
            .expect("read_dir")
            .expect("file written by put() must be found under root()");
        assert_eq!(found.1, "jpeg", "extension round-trips");
        assert_eq!(
            std::fs::read(&found.0).expect("read cached file"),
            b"fake-jpeg-bytes",
            "bytes round-trip"
        );

        // An unknown sha misses cleanly (Ok(None), not an error) — the branch
        // that yields the handler's "no cache entry" 404 rather than "cache empty".
        let miss = find_cache_file(cache.root(), &"0".repeat(64)).expect("read_dir");
        assert!(miss.is_none(), "unknown sha misses cleanly");
    }

    /// Phase 1 of the vision-provenance plan. Until this, the frame
    /// projection at the analyze construction site was `{width, height}`
    /// written inline, and `FrameSource`'s `captured_at` / `scale_factor` /
    /// `kind` / `capture_backend` were discarded silently — nothing failed
    /// when the projection dropped a field, which is exactly how the capture
    /// time was lost in the first place.
    ///
    /// This pins the WIRE KEYS, not the struct: a field renamed or dropped in
    /// serialization is the failure mode, and only a serialize round-trip
    /// sees it.
    #[test]
    fn analyzed_frame_info_carries_frame_source_provenance_to_the_wire() {
        let captured_at = chrono::Utc::now();
        let frame = Frame::from_rgba(
            RgbaImage::new(4, 3),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Window,
                scale_factor: 2.0,
                captured_at,
                capture_backend: Some(qontinui_vision_core::CaptureBackend::MonitorCrop),
            },
        );

        let v = serde_json::to_value(AnalyzedFrameInfo::of(&frame)).expect("serialize");

        assert_eq!(v["width"], 4);
        assert_eq!(v["height"], 3);
        assert_eq!(v["scaleFactor"], 2.0);
        assert_eq!(v["kind"], "window");
        assert_eq!(v["captureBackend"], "MonitorCrop");
        let wire_captured_at = v["capturedAt"].as_str().expect("capturedAt is a string");
        let parsed = chrono::DateTime::parse_from_rfc3339(wire_captured_at)
            .expect("capturedAt must reach the wire as parseable RFC3339")
            .with_timezone(&chrono::Utc);
        assert_eq!(
            parsed, captured_at,
            "capturedAt must be the frame's own capture time, not narrowed away or restamped"
        );
    }

    /// `captureBackend: None` is a STATEMENT — "this frame did not come from
    /// the runner's own desktop window" — and `kind` is what makes it
    /// readable as one. The pairing is the whole reason the absent value is
    /// distinguishable from an unrecorded one, so it is pinned rather than
    /// left to the doc comment alone.
    #[test]
    fn device_frame_omits_capture_backend_and_says_so_through_kind() {
        let frame = Frame::from_rgba(
            RgbaImage::new(1, 1),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Device,
                scale_factor: 1.0,
                captured_at: chrono::Utc::now(),
                capture_backend: None,
            },
        );

        let v = serde_json::to_value(AnalyzedFrameInfo::of(&frame)).expect("serialize");

        assert!(
            v.get("captureBackend").is_none(),
            "a device frame must OMIT captureBackend rather than emit null"
        );
        assert_eq!(
            v["kind"], "device",
            "kind must remain present, because it is what makes the omission readable"
        );
    }

    /// The three snapshot-identity states must stay distinguishable on the
    /// wire. Collapsing them into one `Option<String>` would make "no
    /// snapshot supplied" byte-identical to "snapshot supplied, no id" —
    /// the same collapsed-distinction defect `AnalyzerVerdict` exists to
    /// prevent one level up.
    #[test]
    fn snapshot_attribution_keeps_absent_unattributed_and_attributed_apart() {
        let attributed = qontinui_vision_core::ElementSnapshot {
            snapshot_id: Some("ubs2_abc".to_string()),
            ..Default::default()
        };
        let unattributed = qontinui_vision_core::ElementSnapshot::default();

        let absent = serde_json::to_value(SnapshotAttribution::of(None)).expect("serialize");
        let unattr =
            serde_json::to_value(SnapshotAttribution::of(Some(&unattributed))).expect("serialize");
        let attr =
            serde_json::to_value(SnapshotAttribution::of(Some(&attributed))).expect("serialize");

        assert_eq!(absent["state"], "absent");
        assert_eq!(unattr["state"], "unattributed");
        assert_eq!(attr["state"], "attributed");
        assert_eq!(attr["snapshotId"], "ubs2_abc");

        assert_ne!(
            absent, unattr,
            "\"no snapshot supplied\" and \"snapshot supplied without an id\" \
             must not serialize identically"
        );
        assert!(
            unattr.get("snapshotId").is_none(),
            "an unattributed snapshot must carry no snapshotId key at all"
        );
    }

    /// A refusal to answer is still an observation, and it is still an
    /// observation made at a particular moment. `evaluatedAt` is therefore
    /// non-optional and must survive a `Blocked` verdict — the response a
    /// reader most needs to age is the one that reached no conclusion.
    #[test]
    fn analyze_response_carries_evaluated_at_even_when_blocked() {
        // Through the real projection, and with a snapshot that IS supplied,
        // so a handler that stopped reading `req.snapshot` would fail here.
        // Building the struct literally would only have pinned serde.
        let snapshot = qontinui_vision_core::ElementSnapshot {
            snapshot_id: Some("ubs2_blocked".to_string()),
            ..Default::default()
        };
        let result = qontinui_vision_core::AnalyzerResult::blocked(
            qontinui_vision_core::UnknownCode::InputMissing,
            "no element carries a bbox (0/7)".to_string(),
            None,
            vec![],
        );

        let v = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Layout,
            result,
            None,
            Some(CaptureUnknown::from("Runner window not found".to_string())),
            Some(&snapshot),
            chrono::Utc::now(),
        ))
        .expect("serialize");

        assert_eq!(v["verdict"]["state"], "blocked");
        assert!(
            v["evaluatedAt"].is_string(),
            "a Blocked verdict must still carry evaluatedAt: {v}"
        );
        assert_eq!(
            v["snapshotAttribution"]["snapshotId"], "ubs2_blocked",
            "the caller's snapshot id must reach the wire even under a Blocked verdict"
        );
        assert_eq!(
            v["frame"]["status"], "unknown",
            "no frame was captured, so `frame` is an unknown observation: {v}"
        );
        assert_eq!(v["frame"]["unknown"]["code"], "producer_failed");
        assert!(v["frame"]["unknown"]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("Runner window not found")));
        assert!(v["frame"].get("value").is_none());
        assert!(v["frame"]["provenance"]["observedAt"].is_null());
        assert!(
            v.get("frameError").is_none(),
            "the error-string key is gone"
        );
        assert_eq!(v["provenance"]["producer"]["id"], "vision-core/layout");
        assert_eq!(v["provenance"]["coverage"]["measured"], 0);
        assert_eq!(
            v["provenance"]["coverage"]["unmeasured"][0]["code"],
            "input_missing"
        );
        assert!(v["provenance"]["evaluatedAt"].is_string());
        assert!(
            v["provenance"]["observedAt"].is_null(),
            "layout reads no frame, so the analysis has no sample time"
        );
    }

    /// The analyze handler's frame projection must be the NAMED one. A
    /// literal at the call site is how `FrameSource` was discarded in the
    /// first place, so this pins that a captured frame reaches the wire with
    /// its provenance rather than as `{width, height}`.
    #[test]
    fn analyze_response_carries_frame_provenance_when_a_frame_was_captured() {
        let frame = Frame::from_rgba(
            RgbaImage::new(8, 6),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Window,
                scale_factor: 1.5,
                captured_at: chrono::Utc::now(),
                capture_backend: Some(qontinui_vision_core::CaptureBackend::Webview2CapturePreview),
            },
        );

        let v = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Color,
            qontinui_vision_core::AnalyzerResult::blocked(
                qontinui_vision_core::UnknownCode::InputMissing,
                "n/a".to_string(),
                None,
                vec![],
            ),
            Some(&frame),
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        assert_eq!(v["frame"]["status"], "measured");
        let fv = &v["frame"]["value"];
        assert_eq!(fv["width"], 8);
        assert_eq!(fv["scaleFactor"], 1.5);
        assert_eq!(fv["kind"], "window");
        assert_eq!(fv["captureBackend"], "Webview2CapturePreview");
        assert!(fv["capturedAt"].is_string());
        assert_eq!(
            v["frame"]["provenance"]["observedAt"], fv["capturedAt"],
            "the frame observation's observedAt IS the frame's capture time"
        );
        assert_eq!(
            v["provenance"]["observedAt"], fv["capturedAt"],
            "color reads the frame, so the analysis is dated by it"
        );
        assert_eq!(v["snapshotAttribution"]["state"], "absent");
    }

    /// A baseline registered from a snapshot with a FRACTIONAL bbox must not
    /// report a shift when the same snapshot is checked against it at zero
    /// tolerance. `no_layout_shift_since` compares each element's `region()`
    /// (edge-rounded) with what the baseline recorded, so the baseline has to
    /// record `region()` too: a truncating `as i32` / `as u32` projection of
    /// this box records `{10, 20, 30, 40}` against a current `{11, 20, 30, 41}`
    /// and reads 1px of phantom shift.
    #[test]
    fn a_fractional_bbox_baseline_reads_no_shift_against_its_own_snapshot() {
        let rect = qontinui_vision_core::ElementRect {
            x: 10.6,
            y: 20.4,
            w: 30.5,
            h: 40.7,
        };
        let snapshot = qontinui_vision_core::ElementSnapshot {
            elements: vec![
                qontinui_vision_core::Element {
                    id: "card".to_string(),
                    bbox: Some(rect),
                    ..Default::default()
                },
                // Unmeasured: skipped by the baseline, not an error.
                qontinui_vision_core::Element {
                    id: "hidden".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let bboxes = baseline_element_bboxes(&snapshot);
        assert_eq!(bboxes.len(), 1, "the bbox-less element is skipped");
        let recorded = bboxes["card"];
        assert_eq!(recorded, snapshot.elements[0].region().unwrap());
        assert_eq!(
            recorded,
            Region {
                x: 11,
                y: 20,
                w: 30,
                h: 41
            }
        );
        let truncated = Region {
            x: rect.x as i32,
            y: rect.y as i32,
            w: rect.w as u32,
            h: rect.h as u32,
        };
        assert_ne!(
            recorded, truncated,
            "the fixture must be one where truncation and region() disagree"
        );

        let entry = BaselineRegistryEntry {
            name: "fractional".to_string(),
            sha256: String::new(),
            width: 100,
            height: 100,
            registered_at_unix_ms: 0,
            element_bboxes: bboxes,
            snapshot_id: None,
        };
        let baselines: std::collections::HashMap<String, qontinui_vision_core::BaselineEntry> = [(
            entry.name.clone(),
            qontinui_vision_core::BaselineEntry::from(&entry),
        )]
        .into();
        let result = qontinui_vision_core::evaluate_assertion(
            &qontinui_vision_core::Assertion::NoLayoutShiftSince {
                baseline: "fractional".to_string(),
                tolerance_px: Some(0),
            },
            &qontinui_vision_core::EvalContext {
                snapshot: Some(&snapshot),
                baselines: Some(&baselines),
                ..Default::default()
            },
        );
        assert_eq!(
            result.outcome,
            qontinui_vision_core::AssertionOutcome::Passed,
            "{result:?}"
        );
    }

    /// Phase 2 of the vision-provenance plan. The assert path holds the same
    /// snapshot the analyze path counts, and counting it is a pure O(n) pass
    /// — an assert-only consumer had no answer at all to "what did this
    /// cover".
    ///
    /// Both arms are pinned, because the informative half of `coverage` is
    /// that its absence is a statement: `None` means no snapshot was
    /// supplied, never "the count was skipped".
    #[test]
    fn assert_response_coverage_is_present_with_a_snapshot_and_absent_without() {
        let snapshot = qontinui_vision_core::ElementSnapshot {
            elements: vec![qontinui_vision_core::Element {
                id: "a".to_string(),
                bbox: Some(
                    Region {
                        x: 0,
                        y: 0,
                        w: 10,
                        h: 10,
                    }
                    .into(),
                ),
                ..Default::default()
            }],
            ..Default::default()
        };

        let with_snapshot = serde_json::to_value(AssertResponse::of(
            vec![],
            Some(&snapshot),
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        assert_eq!(with_snapshot["coverage"]["elements"], 1);
        assert_eq!(with_snapshot["coverage"]["withGeometry"], 1);
        assert!(with_snapshot["evaluatedAt"].is_string());
        // An EMPTY assertion list is `unknown`: nothing was evaluated, so
        // nothing held. The two-state `allPassed` answered a vacuous `true`
        // here (`.all()` over an empty iterator).
        assert!(with_snapshot.get("allPassed").is_none());
        assert_eq!(with_snapshot["outcome"], "unknown");
        assert_eq!(
            with_snapshot["outcomeCounts"],
            serde_json::json!({"passed": 0, "failed": 0, "unknown": 0})
        );
        assert_eq!(
            with_snapshot["snapshotAttribution"]["state"],
            "unattributed"
        );

        let without_snapshot = serde_json::to_value(AssertResponse::of(
            vec![],
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        assert!(
            without_snapshot.get("coverage").is_none(),
            "absent coverage must be OMITTED, and readable as \"no snapshot was supplied\" \
             through snapshotAttribution.state"
        );
        assert_eq!(without_snapshot["snapshotAttribution"]["state"], "absent");
    }

    /// The assert handler pays the full frame-capture cost on every call and
    /// used to report nothing about it but `frameError`. Reporting neither
    /// the result nor the provenance is strictly worse than either
    /// alternative, so the provenance is carried — through the same named
    /// projection the analyze path uses.
    #[test]
    fn assert_response_carries_frame_provenance_through_the_same_projection() {
        let frame = Frame::from_rgba(
            RgbaImage::new(2, 2),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Device,
                scale_factor: 1.0,
                captured_at: chrono::Utc::now(),
                capture_backend: None,
            },
        );

        let v = serde_json::to_value(AssertResponse::of(
            vec![],
            None,
            Some(&frame),
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        assert_eq!(v["frame"]["status"], "measured");
        assert_eq!(v["frame"]["value"]["kind"], "device");
        assert!(v["frame"]["value"]["capturedAt"].is_string());
        assert!(
            v["frame"]["value"].get("captureBackend").is_none(),
            "a device frame names no runner-window backend, on either route"
        );
        assert_eq!(
            v["provenance"]["observedAt"], v["frame"]["value"]["capturedAt"],
            "a captured frame dates the assert answer"
        );
    }

    // ========================================================================
    // Phase 4 of the vision-provenance plan
    // (2026-09-07-vision-observations-carry-no-time-and-no-confidence):
    // the RUNNER ROUTE half.
    //
    // qontinui-schemas#167 put `analyzer` and `confidence` on
    // `qontinui_vision_core::Finding` and `confidence` on `AssertionResult`.
    // Nothing in THIS repo asserted they reach the wire — the seven pins
    // above all predate those fields, and across the whole pre-existing test
    // module `Finding`, `AssertionResult`, `confidence`, `findings[` and
    // `results[` each appeared exactly zero times.
    //
    // Why pin it HERE when the crate pins its own serialization
    // (`rust-vision-core/tests/observation_provenance.rs` covers the two
    // `None` treatments directly): because today `AnalyzeResponse::of` does
    // `findings: result.findings` and `AssertResponse::of` does `results,` —
    // direct moves, no projection — and the defect class this plan exists to
    // close is a projection appearing later and quietly narrowing. The
    // original bug was `AnalyzedFrameInfo { width: f.width, height: f.height }`,
    // an inline literal at this exact boundary that dropped ALL FOUR of
    // `FrameSource`'s fields (`kind`, `scale_factor`, `captured_at`,
    // `capture_backend` — `frame.rs`). It had no failure mode: every field it
    // MENTIONED was correct, and omission is not an operation. The crate can
    // be perfectly tested and the runner can still fail to serve what it
    // holds, so these tests hold the boundary rather than the type.
    // ========================================================================

    /// **Anti-narrowing pin for `Finding`.** The durable half of Phase 4.
    ///
    /// Two independent tripwires, in the order they should fire:
    ///
    /// 1. **The exact key set** (asserted FIRST, so its message is the one a
    ///    reader sees) catches a field DROPPED or renamed — the silent
    ///    narrowing. It does **not** catch a `skip_serializing_if` newly
    ///    added to an EXISTING field: this fixture populates every optional
    ///    (see the comment on it below), so no skip condition can fire here.
    ///    That half of the contract is held by the `None`-valued fixtures in
    ///    [`analyze_wire_keeps_unknown_attribution_and_deduced_confidence_apart`]
    ///    and
    ///    [`assert_wire_states_a_deduced_confidence_as_null_rather_than_omitting_it`],
    ///    and if those are ever weakened it goes unguarded — nothing here
    ///    would notice.
    /// 2. **The exhaustive destructure and the full struct literal** catch a
    ///    field ADDED upstream. `Finding` is a plain `pub` struct with public
    ///    fields and no `#[non_exhaustive]` — `assertions/mod.rs`'s module doc
    ///    says so and names this exact consequence, "an honest build break
    ///    rather than silently" — so a new field stops this test compiling and
    ///    whoever re-pins `qontinui-vision-core` has to answer the question
    ///    the original defect never asked: does it reach the wire, and what
    ///    does its absence mean?
    ///
    /// Note the residual hole, so nobody mistakes this for total: a new
    /// `Option` field carrying `skip_serializing_if` and left `None` in the
    /// fixture would compile-break (good) but could then be waved through
    /// without ever reaching the wire. The build break is the prompt; the
    /// judgement is still a human's.
    ///
    /// Expected wire values are LITERALS. Comparing the wire against
    /// `to_value(the_destructured_binding)` would pin nothing at all: both
    /// sides would be the same `Serialize` impl invoked on the same value in
    /// the same process, so they are equal by construction — a `rename_all`
    /// change on `Severity` would move them together and stay green.
    #[test]
    fn finding_reaches_the_analyze_wire_field_for_field() {
        // Every optional field POPULATED, so every key must appear. A fixture
        // with `None`s would let a dropped key hide behind a
        // `skip_serializing_if` and pass.
        let finding = qontinui_vision_core::Finding {
            kind: "contrast".to_string(),
            severity: qontinui_vision_core::Severity::Warning,
            analyzer: Some(qontinui_vision_core::Analyzer::Color),
            region: Some(Region {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            }),
            detail: "sampled contrast 3.1:1 is below the 4.5:1 minimum".to_string(),
            elements: vec!["save-btn".to_string()],
            confidence: Some(0.62),
        };

        // Purely a compile-time exhaustiveness tripwire — EXHAUSTIVE, no `..`.
        // The bindings are discarded on purpose: reading them back through
        // `serde_json::to_value` and comparing against the wire would be a
        // self-comparison that cannot fail. If this stops compiling, `Finding`
        // grew a field — add it to the fixture and to `expected` below.
        let qontinui_vision_core::Finding {
            kind: _,
            severity: _,
            analyzer: _,
            region: _,
            detail: _,
            elements: _,
            confidence: _,
        } = &finding;

        let v = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Color,
            qontinui_vision_core::AnalyzerResult::checked(None, vec![finding.clone()]),
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");
        let wire = v["findings"][0].as_object().unwrap_or_else(|| {
            panic!("the response must carry a `findings` array whose [0] is an object; got {v}")
        });

        // ONE list. `expected_keys` is derived from it, so a field can never be
        // named in the key set and then left without an encoding check — that
        // omission would itself be silent, which is the exact failure mode
        // this change exists to close.
        let expected = [
            ("kind", serde_json::json!("contrast")),
            ("severity", serde_json::json!("warning")),
            ("analyzer", serde_json::json!("color")),
            (
                "region",
                serde_json::json!({"x": 1, "y": 2, "w": 3, "h": 4}),
            ),
            (
                "detail",
                serde_json::json!("sampled contrast 3.1:1 is below the 4.5:1 minimum"),
            ),
            ("elements", serde_json::json!(["save-btn"])),
            ("confidence", serde_json::json!(0.62)),
        ];

        // TRIPWIRE 1 — the exact key set, before any per-field check, so a
        // narrowing reports AS a narrowing rather than as an incidental
        // mismatch on whichever field happened to be read first. Asserting it
        // first also guarantees every `wire[key]` below is present, so the
        // indexing cannot panic.
        let actual_keys: std::collections::BTreeSet<&str> =
            wire.keys().map(String::as_str).collect();
        let expected_keys: std::collections::BTreeSet<&str> =
            expected.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            actual_keys, expected_keys,
            "the `Finding` wire shape moved. A MISSING key is the narrowing \
             this test exists to catch — the projection dropped something the \
             type carries. An EXTRA key means a field was added upstream and \
             reached the wire; that is fine, but record it in `expected` here \
             deliberately rather than letting the shape drift unread."
        );

        // TRIPWIRE 2 — encoding, pinned to literals.
        for (key, want) in expected {
            assert_eq!(
                wire[key], want,
                "`{key}` reached the analyze wire with an unexpected encoding"
            );
        }
    }

    /// **Anti-narrowing pin for `AssertionResult`.** Same two tripwires, and
    /// the same boundary on the first of them (a fully-populated fixture
    /// cannot fire a newly-added skip condition), other route: `/vision/assert` carries `results` across the boundary the way
    /// `/vision/analyze` carries `findings`, and had the same absence of any
    /// pin.
    ///
    /// A struct literal is the natural fixture here because every constructor
    /// on this type (`of`, `pass`, `pass_with`, `fail`, `unknown`,
    /// `with_confidence`) is private to the crate. It is not the only possible
    /// route — `evaluate_assertion` is publicly re-exported and returns one,
    /// and the type derives `Deserialize` — but a literal is what makes the
    /// widening break land here, which is the point.
    #[test]
    fn assertion_result_reaches_the_assert_wire_field_for_field() {
        let result = qontinui_vision_core::AssertionResult {
            passed: true,
            outcome: qontinui_vision_core::AssertionOutcome::Passed,
            code: None,
            detail: Some("read 'Save' from 2 OCR blocks".to_string()),
            assertion: qontinui_vision_core::Assertion::NoOverlap {
                elements: ["save-btn".to_string(), "cancel-btn".to_string()],
                tolerance_px: None,
            },
            confidence: Some(0.81),
        };

        // EXHAUSTIVE, discarded — see the sibling test for why the bindings
        // are not read back and what to do when this stops compiling.
        let qontinui_vision_core::AssertionResult {
            passed: _,
            outcome: _,
            code: _,
            detail: _,
            assertion: _,
            confidence: _,
        } = &result;

        let v = serde_json::to_value(AssertResponse::of(
            vec![result.clone()],
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");
        let wire = v["results"][0].as_object().unwrap_or_else(|| {
            panic!("the response must carry a `results` array whose [0] is an object; got {v}")
        });

        // Deep-pinned fields. `assertion` is deliberately NOT among them — see
        // below.
        let expected = [
            ("passed", serde_json::json!(true)),
            ("outcome", serde_json::json!("passed")),
            ("detail", serde_json::json!("read 'Save' from 2 OCR blocks")),
            ("confidence", serde_json::json!(0.81)),
        ];
        // `assertion` echoes the request DSL, whose own contract
        // (`assertions/mod.rs`) declares adding an optional
        // `#[serde(default)]` field to a variant NON-breaking. A deep-equality
        // pin here would redden on a sanctioned append and blame
        // `AssertionResult`'s encoding for it. This test's claim is that
        // `AssertionResult`'s five fields reach the wire, so the echo is
        // pinned only as far as that claim needs: it arrives as the tagged
        // object, with its operands intact.
        const ASSERTION: &str = "assertion";

        // TRIPWIRE 1 — the exact key set, first.
        let actual_keys: std::collections::BTreeSet<&str> =
            wire.keys().map(String::as_str).collect();
        let expected_keys: std::collections::BTreeSet<&str> = expected
            .iter()
            .map(|(k, _)| *k)
            .chain(std::iter::once(ASSERTION))
            .collect();
        assert_eq!(
            actual_keys, expected_keys,
            "the `AssertionResult` wire shape moved — see the `Finding` twin \
             for how to read this failure"
        );

        // TRIPWIRE 2 — encoding, pinned to literals.
        for (key, want) in expected {
            assert_eq!(
                wire[key], want,
                "`{key}` reached the assert wire with an unexpected encoding"
            );
        }
        assert_eq!(
            wire[ASSERTION]["type"],
            serde_json::json!("no_overlap"),
            "the echoed assertion must arrive as the tagged object, with the \
             variant in its snake_case wire spelling"
        );
        assert_eq!(
            wire[ASSERTION]["elements"],
            serde_json::json!(["save-btn", "cancel-btn"]),
            "the echoed assertion must carry the operands it was evaluated over"
        );
    }

    /// **The two `None`s are OPPOSITE statements, and the wire must say so.**
    ///
    /// `Finding.analyzer: None` means attribution is genuinely UNKNOWN — the
    /// finding was produced outside the `analyzers::run` dispatcher, so
    /// nothing stamped it. An unknown is withheld: the key is **absent**.
    ///
    /// `Finding.confidence: None` is the reverse — a positive claim that the
    /// observation was DEDUCED, not estimated. A withheld key cannot make a
    /// claim, only fail to, so this one is **present and `null`**.
    ///
    /// Both are spelled `Option::None` in Rust and they are not the same
    /// fact. That is why this test reads the SERIALIZED payload: a test that
    /// parsed the response back into a struct and checked `.is_some()` could
    /// not tell "key absent" from "key present and null" at all, and would
    /// stay green through exactly the regression it was written to catch —
    /// someone adding `skip_serializing_if = "Option::is_none"` to
    /// `confidence` and silently turning a statement back into a gap.
    ///
    /// Three states, one payload: absent, present-and-null, and
    /// present-with-a-number.
    #[test]
    fn analyze_wire_keeps_unknown_attribution_and_deduced_confidence_apart() {
        // Stamped by the dispatcher, and resting on an estimated input: both
        // fields carry a value. Spelled as a FULL literal rather than
        // `..Finding::new(..)` so that widening `Finding` breaks this test
        // too — struct-update syntax would absorb a new field silently, and
        // this is the test that asks the absent-vs-null question about it.
        let attributed = qontinui_vision_core::Finding {
            kind: "contrast".to_string(),
            severity: qontinui_vision_core::Severity::Warning,
            analyzer: Some(qontinui_vision_core::Analyzer::Color),
            region: None,
            detail: "sampled contrast below minimum".to_string(),
            elements: Vec::new(),
            confidence: Some(0.62),
        };
        // The real shape of a finding built outside the dispatcher — through
        // the crate's own constructor, so this is not a hand-made straw man.
        // `Finding::new` leaves BOTH fields `None`, which is the whole point:
        // one identical Rust value, two opposite wire treatments.
        let unattributed = qontinui_vision_core::Finding::new(
            "overlap",
            qontinui_vision_core::Severity::Critical,
            "two bboxes intersect",
        );
        assert!(
            unattributed.analyzer.is_none() && unattributed.confidence.is_none(),
            "fixture precondition: `Finding::new` must leave both fields None, \
             or this test is not comparing the two treatments of one value"
        );

        let v = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Color,
            qontinui_vision_core::AnalyzerResult::checked(None, vec![attributed, unattributed]),
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        let stamped = v["findings"][0].as_object().unwrap_or_else(|| {
            panic!("the response must carry a `findings` array whose [0] is an object; got {v}")
        });
        let unstamped = v["findings"][1].as_object().unwrap_or_else(|| {
            panic!("the response must carry a `findings` array whose [1] is an object; got {v}")
        });

        // The asymmetry itself, FIRST — so that when the two treatments
        // converge this is the message that prints, rather than whichever of
        // the two specific asserts below happens to be reached first. The
        // likeliest way to get here is `confidence` having gone missing, so
        // that case is named in the message: State 3's own wording below would
        // otherwise never print for the regression it was written for.
        assert_ne!(
            unstamped.contains_key("analyzer"),
            unstamped.contains_key("confidence"),
            "the two `None` treatments are DELIBERATELY opposite — absent for \
             unknown attribution, null for a stated deduction. If they have \
             converged, one of the two facts is no longer expressible. If \
             `confidence` is the missing one, someone added \
             `skip_serializing_if` and turned a statement back into a gap. \
             Got: {unstamped:?}"
        );

        // State 1 — PRESENT WITH A VALUE.
        assert_eq!(
            stamped.get("analyzer"),
            Some(&serde_json::json!("color")),
            "a dispatcher-stamped finding must name its analyzer on the wire; \
             attribution that survives only in the envelope is lost the moment \
             a caller merges five analyzers' findings into one list, which is \
             exactly what a five-analyzer audit does"
        );
        assert_eq!(
            stamped.get("confidence"),
            Some(&serde_json::json!(0.62)),
            "an estimated observation must carry its number"
        );

        // State 2 — ABSENT. Unknown attribution is withheld, not asserted.
        assert!(
            !unstamped.contains_key("analyzer"),
            "`analyzer: None` is genuinely-unknown attribution and must be \
             OMITTED, never written as null: a null would be a positive claim \
             that no analyzer produced it. Got: {unstamped:?}"
        );

        // State 3 — PRESENT AND NULL. A deduction is a statement, and a
        // statement needs a key.
        assert_eq!(
            unstamped.get("confidence"),
            Some(&serde_json::Value::Null),
            "`confidence: None` is the POSITIVE statement \"this was deduced, \
             not estimated\" and must always emit as null. An omitted key says \
             only \"this producer said nothing\", which is what a payload \
             written before the field existed means — a different fact, and \
             the collapsed distinction this field exists to prevent. \
             Got: {unstamped:?}"
        );
    }

    /// The assert path's half of the same asymmetry. `AssertionResult` has no
    /// `analyzer` field — an assertion is authored, not attributed — so only
    /// `confidence` is in play here, and its `None` is the same positive
    /// statement it is on `Finding`.
    ///
    /// Pinned separately from the `Finding` twin rather than assumed to move
    /// with it: two independent crate types carried through two independent
    /// response structs — either type free to grow its own
    /// `skip_serializing_if`, either response free to grow its own projection.
    /// Nothing couples them.
    #[test]
    fn assert_wire_states_a_deduced_confidence_as_null_rather_than_omitting_it() {
        let deduced = qontinui_vision_core::AssertionResult {
            passed: true,
            outcome: qontinui_vision_core::AssertionOutcome::Passed,
            code: None,
            detail: None,
            assertion: qontinui_vision_core::Assertion::NoOverlap {
                elements: ["a".to_string(), "b".to_string()],
                tolerance_px: None,
            },
            // Exact: two bboxes compared. Not an estimate, and this None says so.
            confidence: None,
        };
        let estimated = qontinui_vision_core::AssertionResult {
            passed: true,
            outcome: qontinui_vision_core::AssertionOutcome::Passed,
            code: None,
            detail: Some("lowest contributing OCR block".to_string()),
            assertion: qontinui_vision_core::Assertion::NoOverlap {
                elements: ["c".to_string(), "d".to_string()],
                tolerance_px: None,
            },
            confidence: Some(0.34),
        };

        let v = serde_json::to_value(AssertResponse::of(
            vec![deduced, estimated],
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");

        let exact = v["results"][0].as_object().unwrap_or_else(|| {
            panic!("the response must carry a `results` array whose [0] is an object; got {v}")
        });
        let ocr = v["results"][1].as_object().unwrap_or_else(|| {
            panic!("the response must carry a `results` array whose [1] is an object; got {v}")
        });

        assert_eq!(
            exact.get("confidence"),
            Some(&serde_json::Value::Null),
            "a deduced verdict must state its exactness as an explicit null, \
             not withhold the key. Got: {exact:?}"
        );
        assert_eq!(
            ocr.get("confidence"),
            Some(&serde_json::json!(0.34)),
            "an OCR-sourced verdict must carry the number it rested on"
        );
    }
}

// ============================================================================
// Capture-backend fallback ladder tests
// (plan 2026-06-07-fleet-capture-backend-telemetry.md work item 4).
//
// Windows-gated: the CapturePreview→monitor-crop fallback ladder is itself
// `#[cfg(windows)]`. The *full* `capture_runner_window_frame` path can't be
// unit-tested because it needs a live Tauri webview window (the live path was
// proven on 2026-06-06). Per the plan, we instead extract and unit-test the
// decision/recording layer the fault-injection seam exercises:
// `record_capture_fallback_inner` (last-fallback record + INFO-once flip) plus
// the monitor-crop counter bump that the real path performs at the end of
// `capture_runner_window_frame`. This is the shape that makes the fallback
// ladder's bookkeeping red-before/green-after without a window.
// ============================================================================
#[cfg(all(test, windows))]
mod capture_fallback_tests {
    use super::record_capture_fallback_inner;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex;

    /// Two forced fallbacks (the `QONTINUI_VISION_FORCE_CAPTURE_FAIL` seam
    /// makes every capture fail): each produces a monitor-crop frame, so the
    /// crop counter bumps once per call; the last-fallback record is populated;
    /// and the INFO-once flag flips exactly ONCE across the two captures
    /// (`record_capture_fallback_inner` returns `true` only on the first).
    ///
    /// This mirrors the bump/record/INFO-once that `capture_runner_window_frame`
    /// performs on the fallback path: `record_capture_fallback` (now delegating
    /// to `..._inner`) at the CapturePreview-failure site, then the
    /// `vision_monitor_crop_count.fetch_add(1)` after the crop succeeds.
    #[test]
    fn forced_fallback_bumps_crop_records_and_flips_info_once() {
        let crop_count = AtomicU64::new(0);
        let fallback_seen = AtomicBool::new(false);
        let last_fallback: Mutex<Option<(String, chrono::DateTime<chrono::Utc>)>> =
            Mutex::new(None);

        // Capture #1 — forced failure → fallback frame produced (MonitorCrop).
        let first_flip = record_capture_fallback_inner(
            &last_fallback,
            &fallback_seen,
            "forced: QONTINUI_VISION_FORCE_CAPTURE_FAIL",
        );
        // The real path bumps the monitor-crop counter when the crop frame is
        // produced (capture_runner_window_frame end).
        crop_count.fetch_add(1, Ordering::Relaxed);

        assert!(
            first_flip,
            "first forced fallback must be the INFO-once edge"
        );
        assert_eq!(
            crop_count.load(Ordering::Relaxed),
            1,
            "monitor_crop_count must bump to 1 after the first fallback frame"
        );
        {
            let g = last_fallback.lock().unwrap();
            let (reason, _at) = g.as_ref().expect("last_fallback must be populated");
            assert!(
                reason.contains("QONTINUI_VISION_FORCE_CAPTURE_FAIL"),
                "recorded reason must reflect the forced failure, got: {reason}"
            );
        }
        assert!(
            fallback_seen.load(Ordering::Relaxed),
            "fallback_seen flag must be flipped after the first fallback"
        );

        // Capture #2 — forced failure again → another fallback frame, but the
        // INFO-once edge must NOT re-flip (subsequent fallbacks log at warn!).
        let second_flip = record_capture_fallback_inner(
            &last_fallback,
            &fallback_seen,
            "forced: QONTINUI_VISION_FORCE_CAPTURE_FAIL",
        );
        crop_count.fetch_add(1, Ordering::Relaxed);

        assert!(
            !second_flip,
            "second fallback must NOT re-trip the INFO-once edge"
        );
        assert_eq!(
            crop_count.load(Ordering::Relaxed),
            2,
            "monitor_crop_count must bump to 2 after the second fallback frame"
        );
    }
}

/// Plan 2026-09-20 Phase 4 acceptance 3 through `/vision/assert`'s
/// `timelineRef` path: the timeline a ref resolves to is what
/// `animation_settled` evaluates; an unresolved ref is unknown, never a pass.
#[cfg(test)]
mod timeline_ref_tests {
    use super::*;
    use crate::journey::read::{LedgerUnavailable, TimelineRefLookup};
    use crate::journey::test_fixtures::{anim, timeline};
    use qontinui_vision_core::{Assertion, AssertionOutcome, EvalContext, UnknownCode};

    fn evaluate(lookup: TimelineRefLookup) -> (Vec<AssertionResult>, TimelineRefResolution) {
        let (t, resolution) = TimelineRefResolution::of("ref-1", "qontinui-web", lookup);
        let ctx = EvalContext {
            timeline: t.as_deref(),
            ..Default::default()
        };
        let mut results: Vec<_> = [
            Assertion::AnimationSettled { region: None },
            Assertion::SettledWithin { ms: 500 },
        ]
        .iter()
        .map(|a| qontinui_vision_core::evaluate_assertion(a, &ctx))
        .collect();
        resolution.annotate(&mut results);
        (results, resolution)
    }

    use qontinui_vision_core::AssertionResult;

    /// The stored projection, as the ledger read returns it.
    fn stored(events: Vec<serde_json::Value>) -> TimelineRefLookup {
        TimelineRefLookup::Found(Box::new(timeline(events, 120).for_ledger()))
    }

    #[test]
    fn animation_settled_fails_when_the_last_event_is_animation_started() {
        let (r, res) = evaluate(stored(vec![anim("animation-started", 50, "spin")]));
        assert!(res.loaded);
        assert_eq!(r[0].outcome, AssertionOutcome::Failed, "{r:?}");
    }

    #[test]
    fn animation_settled_passes_when_it_ended() {
        let (r, _) = evaluate(stored(vec![
            anim("animation-started", 50, "spin"),
            anim("animation-ended", 90, "spin"),
        ]));
        assert_eq!(r[0].outcome, AssertionOutcome::Passed, "{r:?}");
        assert_eq!(
            r[1].outcome,
            AssertionOutcome::Passed,
            "settled at 120 <= 500"
        );
    }

    #[test]
    fn a_bad_ref_is_unknown_with_the_resolution_code_never_a_pass() {
        for (lookup, code) in [
            (TimelineRefLookup::NotFound, UnknownCode::NoObservations),
            (TimelineRefLookup::NoTimeline, UnknownCode::InputMissing),
            (TimelineRefLookup::Unparseable, UnknownCode::ProducerFailed),
            (
                TimelineRefLookup::Withdrawn("2026-10-01T00:00:00Z".into()),
                UnknownCode::StaleInput,
            ),
            (
                TimelineRefLookup::Unavailable(LedgerUnavailable::SchemaAbsent),
                UnknownCode::LedgerSchemaAbsent,
            ),
            (
                TimelineRefLookup::Unavailable(LedgerUnavailable::Failed("x".into())),
                UnknownCode::ProducerFailed,
            ),
        ] {
            let (r, res) = evaluate(lookup);
            assert!(!res.loaded);
            for result in &r {
                assert_eq!(result.outcome, AssertionOutcome::Unknown, "{result:?}");
                assert!(!result.passed);
                assert_eq!(result.code, Some(code));
            }
        }
    }

    /// A ref the app-scoped read did not find (another app's observation
    /// included) is unknown and says which app it was looked up in.
    #[test]
    fn a_ref_not_found_in_the_app_names_the_app() {
        let (r, res) = evaluate(TimelineRefLookup::NotFound);
        assert_eq!(res.app_id, "qontinui-web");
        assert!(res
            .unknown
            .as_ref()
            .unwrap()
            .detail
            .contains("of app \"qontinui-web\""));
        assert!(r.iter().all(|x| x.outcome == AssertionOutcome::Unknown));
    }

    /// The agent-facing hint states the scoping, so a caller is never left to
    /// discover it from an unknown.
    #[test]
    fn the_request_hint_states_that_timeline_ref_is_app_scoped() {
        let prose = <AssertRequest as RequestHints>::shape_error_suggestions()
            .unwrap()
            .join(" ");
        assert!(prose.contains("timelineRef"), "{prose}");
        assert!(prose.contains("resolves only within the app"), "{prose}");
        assert!(prose.contains("`target`"), "{prose}");
    }

    #[test]
    fn the_request_accepts_both_spellings_of_timeline_ref() {
        for body in [
            r#"{"assertions":[{"type":"animation_settled"}],"timelineRef":"abc"}"#,
            r#"{"assertions":[{"type":"animation_settled"}],"timeline_ref":"abc"}"#,
        ] {
            let req: AssertRequest = serde_json::from_str(body).unwrap();
            assert_eq!(req.timeline_ref.as_deref(), Some("abc"));
        }
    }
}

/// Frame B (plan 2026-10-13-image-generation-and-visual-judgment, Phase 16):
/// the request checks, the supplied-frame decoding, the pass-through to
/// vision-core, and what the responses report.
#[cfg(test)]
mod text_hidden_tests {
    use super::*;

    // ── the fixes, pinned at their production call sites (by source) ──────

    /// The body of the first `fn` whose signature starts with `sig`, up to the
    /// first line that closes a top-level item.
    fn fn_body<'a>(src: &'a str, sig: &str) -> &'a str {
        let (_, rest) = src
            .split_once(sig)
            .unwrap_or_else(|| panic!("{sig} not found"));
        rest.split_once("\n}\n").map_or(rest, |(body, _)| body)
    }

    /// The code in front of a statement starting at the end of `head`: the
    /// trailing text of `head` back to the previous statement's end (a line
    /// ending in `;`, `{` or `}`), skipping blank and `//` comment lines.
    fn gate_lead(head: &str) -> String {
        let mut lines = head.split('\n').rev();
        let mut lead = vec![lines.next().unwrap_or_default().trim().to_string()];
        for line in lines {
            let t = line.trim();
            if t.is_empty() || t.starts_with("//") {
                continue;
            }
            if t.ends_with(';') || t.ends_with('{') || t.ends_with('}') {
                break;
            }
            lead.push(t.to_string());
        }
        lead.reverse();
        lead.join(" ").trim().to_string()
    }

    #[test]
    fn the_gate_lead_sees_a_binding_on_the_line_above() {
        assert_eq!(gate_lead("    x();\n    // note\n    "), "");
        assert_eq!(gate_lead("    x();\n    let _ =\n    "), "let _ =");
        assert_eq!(gate_lead("    x();\n    let _ = "), "let _ =");
    }

    fn pos(body: &str, needle: &str) -> usize {
        body.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` not found in:\n{body}"))
    }

    /// Both handlers refuse an untrusted origin BEFORE any frame is captured,
    /// any text hidden or any frame B decoded — all of which happen in
    /// `capture_frames`.
    ///
    /// A source scan, so it has an inherent limit: it reads the gate statement,
    /// not control flow, and a gate wrapped in a block that never runs (`if
    /// false { … }`) still passes it. What the refusal decides is pinned
    /// behaviourally by `frame_b_is_refused_to_an_untrusted_origin` on
    /// [`refuse_untrusted_frame_b`] itself; no handler-level 403 test exists,
    /// because these handlers take a full `ApiState` that this crate's tests
    /// have no constructor for.
    #[test]
    fn both_handlers_gate_the_origin_before_any_capture_or_decode() {
        let src = include_str!("vision_routes.rs");
        for handler in [
            "async fn vision_analyze_handler(",
            "async fn vision_assert_handler(",
        ] {
            let body = fn_body(src, handler);
            assert!(
                body.contains(
                    "Option<axum::Extension<crate::mcp::origin_guard::RequesterPrincipal>>"
                ),
                "{handler} must take the requester principal"
            );
            let gate = pos(body, "refuse_untrusted_frame_b(");
            assert!(
                body.get(gate..)
                    .is_some_and(|rest| rest.contains("principal.as_deref()")),
                "{handler} must gate on the requester it was given"
            );
            assert!(
                gate < pos(body, "capture_frames("),
                "{handler} must refuse before capturing, hiding or decoding"
            );
            // And its result must be acted on: a call whose refusal is ignored
            // gates nothing. The gate STATEMENT — from the call to its first
            // `;` — must map the refusal to the 403 and `?` it, with nothing
            // that discards or replaces the error on the way.
            let statement = body
                .get(gate..)
                .and_then(|rest| rest.split_once(';'))
                .map(|(stmt, _)| format!("{stmt};"))
                .expect("the gate statement ends");
            assert!(
                statement.contains("StatusCode::FORBIDDEN") && statement.ends_with(")?;"),
                "{handler} must return the 403: {statement}"
            );
            for evasion in [".ok()", ".or(", ".or_else(", ".unwrap_or", "let _"] {
                assert!(
                    !statement.contains(evasion),
                    "{handler}: `{evasion}` discards the refusal: {statement}"
                );
            }
            // And nothing in front of the call: the code between the previous
            // statement's end and the call (comments aside) must be empty, so
            // no `let _ =` or other binding — on this line or the one above —
            // swallows it.
            let lead = gate_lead(body.get(..gate).unwrap_or_default());
            assert!(
                lead.is_empty(),
                "{handler}: the gate must not be bound away: `{lead}`"
            );
            assert!(gate < pos(body, "check_text_hidden_request("), "{handler}");
        }
    }

    /// The arm takes EVERY capture permit, owned so the guard can hand them on,
    /// and its abort restore hands the lock, the permits and the hide's times
    /// to the shared cancel restore (`text_visibility::restore_after_cancel`,
    /// whose retry, TTL hold and release order its paused-clock tests pin),
    /// spawned over the real request, the real bump and the real TTL-bump
    /// scheduler. A source pin because `ApiState` has no test constructor.
    #[test]
    fn the_arm_wiring_is_the_real_one() {
        let src = include_str!("vision_routes.rs");
        let body = fn_body(src, "async fn capture_text_hidden_arm(");
        assert!(
            body.contains(".acquire_many_owned(VISION_CAPTURE_PERMITS)"),
            "{body}"
        );

        let (_, abort) = body
            .split_once("let abort_restore =")
            .expect("the abort restore");
        let (abort, call) = abort
            .split_once("let out = capture_text_hidden_pair(")
            .expect("abort restore precedes the call");
        let params: String = abort
            .split_once('{')
            .map(|(head, _)| head.split_whitespace().collect())
            .unwrap_or_default();
        assert_eq!(
            params,
            "move|lock:PairLockGuard,permits:tokio::sync::OwnedSemaphorePermit,times:HideTimes|",
            "it takes the lock, the permits and the hide's times"
        );
        let (_, args) = abort
            .split_once("let restore = restore_after_cancel(")
            .expect("the shared cancel restore");
        // Its arguments run to the paren that closes the call: the send closure
        // inside them ends statements with `);` of its own, so no terminator
        // string marks the end. Parens inside a comment or a literal in those
        // arguments are counted too. An unbalanced `(` carries the cut past the
        // call's own paren, which fails the `expect` or the `runtime.spawn`
        // check below; an unbalanced `)` cuts the arguments short, which can
        // only lose a pinned argument, never pass a wrong one.
        let close = args
            .char_indices()
            .scan(1i32, |depth, (i, c)| {
                match c {
                    '(' => *depth += 1,
                    ')' => *depth -= 1,
                    _ => {}
                }
                Some((i, *depth))
            })
            .find(|&(_, depth)| depth == 0)
            .map(|(i, _)| i)
            .expect("the call to restore_after_cancel closes");
        let (args, spawn) = args.split_at(close);
        let mut at = 0;
        for arg in [
            "super::request::ui_bridge_request_sync(&state, kind, body)",
            "move || bump_mutation_id(&bump_state),",
            "move |delay_ms| schedule_mutation_bump(&abort_state, delay_ms),",
            "lock,",
            "permits,",
            "times,",
        ] {
            let found = args
                .get(at..)
                .and_then(|rest| rest.find(arg))
                .unwrap_or_else(|| panic!("`{arg}` not in order in:\n{args}"));
            at += found + arg.len();
        }
        assert!(spawn.contains("runtime.spawn(restore)"), "{spawn}");

        assert!(
            call.contains("capture_runner_window_frame_permitted(state)"),
            "{call}"
        );
        assert!(
            call.contains("schedule_mutation_bump(state, delay_ms)"),
            "{call}"
        );
        assert!(call.contains("abort_restore,"), "{call}");
    }

    // ── frame B (text hidden): request checks, decoding, pass-through ─────

    #[test]
    fn a_frame_b_request_that_cannot_be_honoured_is_refused() {
        let png = TextHiddenFrameRequest {
            png_base64: Some("x".into()),
            sha256: None,
        };
        let ids = vec!["heading".to_string()];
        assert!(check_text_hidden_request(None, None, false, None, false, true).is_ok());
        assert!(check_text_hidden_request(
            Some(&png),
            Some(&ids),
            false,
            Some("phone"),
            true,
            true
        )
        .is_ok());
        assert!(check_text_hidden_request(None, None, true, None, true, true).is_ok());
        // Without a snapshot, frame B has no text to be read at: captureTextHidden
        // is refused before anything is hidden. A supplied frame B alters nothing
        // and is still accepted.
        let err = check_text_hidden_request(None, None, true, None, true, false)
            .expect_err("captureTextHidden without a snapshot");
        assert!(
            err.contains("captureTextHidden needs a `snapshot`"),
            "{err}"
        );
        assert!(check_text_hidden_request(Some(&png), None, false, None, true, false).is_ok());
        let cases = [
            (Some(&png), None, true, None, true, "exclusive"),
            (None, None, true, Some("phone"), true, "OWN webview only"),
            (
                None,
                None,
                true,
                None,
                false,
                "captureTextHidden hides the page's text for frame B, and nothing",
            ),
            (
                Some(&png),
                None,
                false,
                None,
                false,
                "textHiddenFrame is frame B, and nothing",
            ),
            (
                None,
                Some(ids.as_slice()),
                false,
                None,
                true,
                "no textHiddenFrame was supplied",
            ),
            (
                None,
                Some(ids.as_slice()),
                true,
                None,
                true,
                "the runner reports",
            ),
        ];
        for (supplied, ids, capture, target, reads, needle) in cases {
            let err = check_text_hidden_request(supplied, ids, capture, target, reads, true)
                .expect_err(needle);
            assert!(err.contains(needle), "{err} lacks {needle}");
        }
        for (b64, sha, needle) in [
            (Some("x"), Some("y"), "exactly one"),
            (None, None, "exactly one"),
            (None, Some("abc"), "64 hex"),
        ] {
            let f = TextHiddenFrameRequest {
                png_base64: b64.map(str::to_string),
                sha256: sha.map(str::to_string),
            };
            let err =
                check_text_hidden_request(Some(&f), None, false, None, true, true).unwrap_err();
            assert!(err.contains(needle), "{err} lacks {needle}");
        }
        // Unknown keys are refused at the shape, not ignored.
        assert!(
            serde_json::from_value::<TextHiddenFrameRequest>(serde_json::json!({"png": "x"}))
                .is_err()
        );
    }

    fn png_bytes(img: &RgbaImage) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode png");
        buf.into_inner()
    }

    #[test]
    fn a_supplied_frame_b_decodes_at_frame_as_scale_factor() {
        use base64::Engine as _;
        let img = RgbaImage::from_pixel(8, 6, image::Rgba([1, 2, 3, 255]));
        let bytes = png_bytes(&img);
        let dir = tempfile::tempdir().unwrap();

        let b64 = TextHiddenFrameRequest {
            png_base64: Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
            sha256: None,
        };
        let f = decode_text_hidden_frame(&b64, 2.0, (8, 6), dir.path()).expect("decodes");
        assert_eq!((f.width, f.height), (8, 6));
        assert_eq!(f.source.scale_factor, 2.0);
        assert_eq!(
            f.source.kind,
            qontinui_vision_core::FrameSourceKind::Synthetic
        );

        let sha = "ab".repeat(32);
        std::fs::write(dir.path().join(format!("{sha}.png")), &bytes).unwrap();
        // An uppercase digest finds the lowercase-named entry.
        let by_sha = TextHiddenFrameRequest {
            png_base64: None,
            sha256: Some(sha.to_ascii_uppercase()),
        };
        let f = decode_text_hidden_frame(&by_sha, 1.5, (8, 6), dir.path()).expect("from the cache");
        assert_eq!(f.buffer, img);
        assert_eq!(f.source.scale_factor, 1.5);

        let missing = TextHiddenFrameRequest {
            png_base64: None,
            sha256: Some("cd".repeat(32)),
        };
        assert!(decode_text_hidden_frame(&missing, 1.0, (8, 6), dir.path())
            .unwrap_err()
            .contains("no vision cache entry"));
        let garbage = TextHiddenFrameRequest {
            png_base64: Some("not base64!".into()),
            sha256: None,
        };
        assert!(decode_text_hidden_frame(&garbage, 1.0, (8, 6), dir.path())
            .unwrap_err()
            .contains("not base64"));
    }

    #[test]
    fn a_supplied_frame_b_must_be_a_png_of_frame_as_size() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let b64 = |bytes: &[u8]| TextHiddenFrameRequest {
            png_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            sha256: None,
        };
        let img = RgbaImage::from_pixel(8, 6, image::Rgba([1, 2, 3, 255]));

        // Another size is refused from the header, before any pixel is decoded.
        let err =
            decode_text_hidden_frame(&b64(&png_bytes(&img)), 1.0, (9, 6), dir.path()).unwrap_err();
        assert!(err.contains("8x6 px and the frame is 9x6 px"), "{err}");

        // Another format is refused even at the right size.
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img.clone())
            .to_rgb8()
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let err = decode_text_hidden_frame(&b64(&jpeg.into_inner()), 1.0, (8, 6), dir.path())
            .unwrap_err();
        assert!(err.contains("must be a PNG (got Jpeg)"), "{err}");

        // A cache entry that is not a PNG is refused by its extension.
        let sha = "ef".repeat(32);
        std::fs::write(dir.path().join(format!("{sha}.jpeg")), b"x").unwrap();
        let by_sha = TextHiddenFrameRequest {
            png_base64: None,
            sha256: Some(sha),
        };
        let err = decode_text_hidden_frame(&by_sha, 1.0, (8, 6), dir.path()).unwrap_err();
        assert!(err.contains("not a PNG"), "{err}");

        // A header that lies about its size cannot make the decoder allocate past
        // frame A's: the limits are frame A's own dimensions.
        let mut forged = png_bytes(&img);
        // IHDR height (bytes 20..24) -> 60000. Refused from the header: by the
        // size check, or by the PNG decoder's own checksum on the edited chunk.
        forged[20..24].copy_from_slice(&60_000u32.to_be_bytes());
        let err = decode_text_hidden_frame(&b64(&forged), 1.0, (8, 6), dir.path()).unwrap_err();
        assert!(
            err.contains("8x60000") || err.contains("PNG header"),
            "{err}"
        );
    }

    #[test]
    fn frame_b_from_another_capture_backend_is_discarded() {
        use super::super::text_visibility::TextHiddenPair;
        use qontinui_vision_core::CaptureBackend;
        let frame = |backend| {
            Frame::from_rgba(
                RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 255])),
                FrameSource {
                    kind: qontinui_vision_core::FrameSourceKind::Window,
                    scale_factor: 1.0,
                    captured_at: chrono::Utc::now(),
                    capture_backend: Some(backend),
                },
            )
        };
        // Through the arm's own outcome mapping, so dropping the backend check
        // from it turns this red.
        let pair = |b| TextHiddenPair {
            frame_a: Ok(frame(CaptureBackend::Webview2CapturePreview)),
            frame_b: Ok(frame(b)),
            run: None,
        };
        let (a, a_err, same) = text_hidden_from_pair(pair(CaptureBackend::Webview2CapturePreview));
        assert!(a.is_some() && a_err.is_none());
        assert!(same.frame.is_some(), "{:?}", same.error);
        let (a, _, mixed) = text_hidden_from_pair(pair(CaptureBackend::MonitorCrop));
        assert!(a.is_some(), "frame A stands");
        assert!(
            mixed.frame.is_none(),
            "frame B from another backend is dropped"
        );
        let err = mixed.error.expect("and says why");
        assert!(err.contains("Webview2CapturePreview"), "{err}");
        assert!(err.contains("MonitorCrop"), "{err}");
    }

    /// The decode runs under frame A's limits: a correctly sized PNG whose
    /// decode would allocate past a deliberately tiny ceiling is refused, not
    /// decoded; the same PNG under the production ceiling decodes.
    #[test]
    fn a_supplied_frame_b_decodes_under_limits() {
        let img = RgbaImage::from_pixel(64, 64, image::Rgba([9, 9, 9, 255]));
        let bytes = png_bytes(&img);
        let limits = text_hidden_frame_limits((64, 64), TEXT_HIDDEN_FRAME_MAX_ALLOC);
        assert_eq!(limits.max_image_width, Some(64));
        assert_eq!(limits.max_image_height, Some(64));
        assert_eq!(decode_png_limited(&bytes, limits).expect("fits"), img);
        let err = decode_png_limited(&bytes, text_hidden_frame_limits((64, 64), 1_024))
            .expect_err("64x64 RGBA is 16 KiB, past a 1 KiB ceiling");
        assert!(err.contains("not a decodable PNG"), "{err}");
        let err = decode_png_limited(&bytes, text_hidden_frame_limits((32, 32), u64::MAX))
            .expect_err("wider than frame A");
        assert!(err.contains("not a decodable PNG"), "{err}");
    }

    /// The supplied frame's file read and decode run on the blocking pool, not
    /// the calling tokio worker. Pinned on the helper `capture_frames` routes
    /// them through: a current-thread runtime runs async code on the test's own
    /// thread, so a different thread id is the blocking pool.
    #[test]
    fn blocking_work_runs_off_the_worker() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let here = std::thread::current().id();
        let there = rt
            .block_on(off_worker(|| Ok::<_, String>(std::thread::current().id())))
            .unwrap();
        assert_ne!(here, there, "the work ran on the calling thread");
    }

    /// `captureTextHidden` and a supplied `textHiddenFrame` are refused to a
    /// browser origin the guard does not class as FirstParty, before anything
    /// is captured, hidden or decoded.
    #[test]
    fn frame_b_is_refused_to_an_untrusted_origin() {
        use crate::mcp::origin_guard::{OriginClass, RequesterPrincipal};
        let p = |class| RequesterPrincipal {
            class,
            origin: None,
        };
        for class in [OriginClass::NonBrowser, OriginClass::FirstParty] {
            assert!(refuse_untrusted_frame_b(Some(&p(class)), false, true).is_ok());
            assert!(refuse_untrusted_frame_b(Some(&p(class)), true, false).is_ok());
        }
        for class in [
            OriginClass::Foreign,
            OriginClass::Extension,
            OriginClass::Trusted,
        ] {
            let err = refuse_untrusted_frame_b(Some(&p(class)), false, true).unwrap_err();
            assert!(err.contains(class.as_str()), "{err}");
            assert!(err.contains("captureTextHidden"), "{err}");
            let err = refuse_untrusted_frame_b(Some(&p(class)), true, false).unwrap_err();
            assert!(err.contains("textHiddenFrame"), "{err}");
        }
        // No principal is UNKNOWN, refused; no frame B asked for, nothing to gate.
        assert!(refuse_untrusted_frame_b(None, false, true)
            .unwrap_err()
            .contains("unknown"));
        assert!(refuse_untrusted_frame_b(Some(&p(OriginClass::Foreign)), false, false).is_ok());
    }

    /// How a body is sent through [`limit_untrusted_vision_body`].
    enum Sent {
        /// With a `Content-Length` of this many bytes, over a body that never
        /// yields: answering at all proves it was not read.
        DeclaredOnly(usize),
        /// With a `Content-Length` and the body itself.
        Declared(usize),
        /// Chunked: no `Content-Length`, the body in 64 KiB chunks.
        Chunked(usize),
    }

    /// One request through the untrusted body limit in front of a stand-in
    /// handler mounted as `routes()` mounts the two vision routes (the
    /// route's [`VISION_FRAME_BODY_LIMIT`] under the middleware): the status,
    /// and the body length the handler received, if it ran. A stand-in because
    /// the real handlers take an `ApiState` this crate's tests cannot build;
    /// `both_vision_frame_routes_mount_the_untrusted_body_limit` pins the
    /// mount.
    async fn through_the_body_limit(
        class: Option<crate::mcp::origin_guard::OriginClass>,
        sent: Sent,
    ) -> (StatusCode, Option<usize>) {
        use tower::ServiceExt;
        let reached: Arc<std::sync::Mutex<Option<usize>>> = Default::default();
        let r = reached.clone();
        let route = post(move |bytes: axum::body::Bytes| async move {
            *r.lock().unwrap() = Some(bytes.len());
            StatusCode::OK
        })
        .layer(DefaultBodyLimit::max(VISION_FRAME_BODY_LIMIT))
        .layer(axum::middleware::from_fn(limit_untrusted_vision_body));
        let mut app: Router = Router::new().route("/vision", route);
        if let Some(class) = class {
            app = app.layer(axum::Extension(
                crate::mcp::origin_guard::RequesterPrincipal {
                    class,
                    origin: None,
                },
            ));
        }
        let chunks = |len: usize| {
            let chunk = 64 * 1024;
            let pieces: Vec<Result<axum::body::Bytes, std::io::Error>> = (0..len)
                .step_by(chunk)
                .map(|at| Ok(axum::body::Bytes::from(vec![b' '; chunk.min(len - at)])))
                .collect();
            Body::from_stream(futures::stream::iter(pieces))
        };
        let request = axum::http::Request::post("/vision");
        let request = match sent {
            Sent::DeclaredOnly(len) => {
                request
                    .header(header::CONTENT_LENGTH, len)
                    .body(Body::from_stream(futures::stream::pending::<
                        Result<axum::body::Bytes, std::io::Error>,
                    >()))
            }
            Sent::Declared(len) => request
                .header(header::CONTENT_LENGTH, len)
                .body(Body::from(vec![b' '; len])),
            Sent::Chunked(len) => request.body(chunks(len)),
        }
        .unwrap();
        let response =
            tokio::time::timeout(std::time::Duration::from_secs(30), app.oneshot(request))
                .await
                .expect("answered without waiting on a body it should not read")
                .unwrap();
        let status = response.status();
        let reached = *reached.lock().unwrap();
        (status, reached)
    }

    /// `vision/analyze` and `vision/assert` take up to 32 MiB only from the
    /// requesters that may send frame B. Any other — every browser class but
    /// the runner's own, and an absent principal (UNKNOWN) — is held to 2 MiB
    /// BEFORE the extractor reads the body: a `Content-Length` over it is a
    /// 413 without the body being read, a chunked body is a 413 once it passes
    /// the limit, and in neither case does the handler run. A body within the
    /// limit reaches the handler whole.
    #[tokio::test]
    async fn an_untrusted_requester_is_held_to_2_mib_before_the_body_is_read() {
        use crate::mcp::origin_guard::OriginClass;
        let limit = UNTRUSTED_VISION_BODY_LIMIT;
        let big = 3 * 1024 * 1024;
        for class in [
            None,
            Some(OriginClass::Foreign),
            Some(OriginClass::Extension),
            Some(OriginClass::Trusted),
        ] {
            for (sent, want) in [
                (
                    Sent::DeclaredOnly(limit + 1),
                    (StatusCode::PAYLOAD_TOO_LARGE, None),
                ),
                (
                    Sent::DeclaredOnly(big),
                    (StatusCode::PAYLOAD_TOO_LARGE, None),
                ),
                (
                    Sent::Chunked(limit + 1),
                    (StatusCode::PAYLOAD_TOO_LARGE, None),
                ),
                (Sent::Chunked(big), (StatusCode::PAYLOAD_TOO_LARGE, None)),
                (Sent::Chunked(limit), (StatusCode::OK, Some(limit))),
                (Sent::Declared(limit), (StatusCode::OK, Some(limit))),
                (Sent::Declared(1024), (StatusCode::OK, Some(1024))),
            ] {
                let label = match &sent {
                    Sent::DeclaredOnly(n) => format!("declared-only {n}"),
                    Sent::Declared(n) => format!("declared {n}"),
                    Sent::Chunked(n) => format!("chunked {n}"),
                };
                assert_eq!(
                    through_the_body_limit(class, sent).await,
                    want,
                    "{class:?}, {label}"
                );
            }
        }
    }

    /// A NonBrowser or FirstParty requester passes the middleware untouched,
    /// under the route's own 32 MiB limit.
    #[tokio::test]
    async fn a_trusted_requester_keeps_the_32_mib_limit() {
        use crate::mcp::origin_guard::OriginClass;
        let big = 3 * 1024 * 1024;
        for class in [OriginClass::NonBrowser, OriginClass::FirstParty] {
            assert_eq!(
                through_the_body_limit(Some(class), Sent::Declared(big)).await,
                (StatusCode::OK, Some(big)),
                "{class:?}"
            );
            assert_eq!(
                through_the_body_limit(Some(class), Sent::Chunked(big)).await,
                (StatusCode::OK, Some(big)),
                "{class:?}"
            );
            // Past the route's own limit, axum's extractor refuses it.
            assert_eq!(
                through_the_body_limit(Some(class), Sent::Declared(VISION_FRAME_BODY_LIMIT + 1))
                    .await
                    .1,
                None,
                "{class:?}"
            );
        }
    }

    /// The two frame-B routes and the component-baseline store mount the
    /// untrusted body limit, as the stand-in in `through_the_body_limit` does —
    /// and no other vision route needs it, since only these three raise the
    /// body limit.
    #[test]
    fn both_vision_frame_routes_mount_the_untrusted_body_limit() {
        let src = include_str!("vision_routes.rs");
        let routes = fn_body(src, "pub fn routes() -> Router<Arc<ApiState>> {");
        for path in [
            "\"/ui-bridge/vision/analyze\"",
            "\"/ui-bridge/vision/assert\"",
            "\"/ui-bridge/vision/component-baseline\"",
        ] {
            let (_, rest) = routes.split_once(path).expect(path);
            let (mount, _) = rest.split_once(".route(").unwrap_or((rest, ""));
            let limit = pos(mount, "DefaultBodyLimit::max(VISION_FRAME_BODY_LIMIT)");
            let guard = pos(
                mount,
                "axum::middleware::from_fn(limit_untrusted_vision_body)",
            );
            assert!(
                limit < guard,
                "{path}: the middleware wraps the route: {mount}"
            );
        }
        assert_eq!(
            routes.matches("DefaultBodyLimit::max(").count(),
            3,
            "a route that raises the body limit needs the untrusted limit too: {routes}"
        );
        assert_eq!(
            routes.matches("limit_untrusted_vision_body").count(),
            3,
            "{routes}"
        );
    }

    /// The vision capture cache keys on the mutation id: a capture cached on
    /// one side of a hide must not answer for the other side of it.
    #[tokio::test]
    async fn a_hide_changes_the_capture_cache_key() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let mutation_id = Arc::new(AtomicU64::new(7));
        let req = CaptureRequest::default();
        let before = capture_cache_key(mutation_id.load(Ordering::Relaxed), &req);
        let m = Arc::clone(&mutation_id);
        let _ = super::super::text_visibility::direct_set(
            serde_json::json!({"hidden": true}),
            |_kind, _body| std::future::ready(Ok(serde_json::json!({"success": true}))),
            move || {
                m.fetch_add(1, Ordering::Relaxed);
            },
            |_| {},
        )
        .await;
        let after = capture_cache_key(mutation_id.load(Ordering::Relaxed), &req);
        assert_ne!(
            before, after,
            "a frame cached before the hide must miss after it"
        );
    }

    /// A white heading painted over a dark hero image (frame A) and the same
    /// page with the heading's glyphs transparent (frame B), with its snapshot.
    fn text_over_image_pair() -> (Frame, Frame, qontinui_vision_core::ElementSnapshot) {
        use qontinui_vision_core::{Element, ElementMedia, MediaKind, ObjectFit, Rgb};
        let dark = image::Rgba([30, 30, 60, 255]);
        let b = RgbaImage::from_pixel(200, 100, dark);
        let mut a = b.clone();
        // Glyph-like strokes inside the heading's box: 2 px bars, 4 px apart.
        for x in (24..176).step_by(6) {
            for y in 34..66 {
                for dx in 0..2 {
                    a.put_pixel(x + dx, y, image::Rgba([255, 255, 255, 255]));
                }
            }
        }
        let frame = |img: RgbaImage| {
            Frame::from_rgba(img, qontinui_vision_core::FrameSource::synthetic_now())
        };
        let region = |x, y, w, h| qontinui_vision_core::Region { x, y, w, h };
        let snapshot = qontinui_vision_core::ElementSnapshot {
            elements: vec![
                Element {
                    id: "hero".into(),
                    bbox: Some(region(0, 0, 200, 100).into()),
                    media: Some(ElementMedia {
                        object_fit: Some(ObjectFit::Fill),
                        ..ElementMedia::new(MediaKind::Img)
                    }),
                    ..Default::default()
                },
                Element {
                    id: "heading".into(),
                    bbox: Some(region(20, 30, 160, 40).into()),
                    text: Some("Measured on real pixels".into()),
                    fg_color: Some(Rgb::new(255, 255, 255)),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        (frame(a), frame(b), snapshot)
    }

    fn contrast_assertion() -> Vec<qontinui_vision_core::Assertion> {
        vec![qontinui_vision_core::Assertion::TextOverImageContrast {
            min_ratio: Some(4.5),
            percentile: None,
        }]
    }

    #[test]
    fn evaluate_assertions_passes_frame_b_and_its_ids_to_vision_core() {
        use qontinui_vision_core::{AssertionOutcome, UnknownCode};
        let (a, b, snap) = text_over_image_pair();
        let with_b = evaluate_assertions(
            &contrast_assertion(),
            Some(&snap),
            Some(&a),
            Some(&b),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            with_b[0].outcome,
            AssertionOutcome::Passed,
            "white on a dark image, measured with frame B: {:?}",
            with_b[0]
        );

        let without_b = evaluate_assertions(
            &contrast_assertion(),
            Some(&snap),
            Some(&a),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(without_b[0].outcome, AssertionOutcome::Unknown);
        assert_eq!(without_b[0].code, Some(UnknownCode::NeedsMultiFrameInput));

        // Ids reported hidden that leave the heading out: it is unmeasured.
        let others = vec!["hero".to_string()];
        let not_reported = evaluate_assertions(
            &contrast_assertion(),
            Some(&snap),
            Some(&a),
            Some(&b),
            Some(&others),
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            not_reported[0].outcome,
            AssertionOutcome::Unknown,
            "a heading not reported hidden must not be measured: {:?}",
            not_reported[0]
        );
    }

    #[test]
    fn run_analyzer_passes_frame_b_and_its_ids_to_vision_core() {
        let (a, b, snap) = text_over_image_pair();
        let status = |b: Option<&Frame>, ids: Option<&[String]>| {
            let result = run_analyzer(
                qontinui_vision_core::Analyzer::Image,
                Some(&a),
                b,
                ids,
                Some(&snap),
            );
            let v = serde_json::to_value(result.image_values.expect("image values"))
                .expect("serialize");
            v["images"]
                .as_array()
                .and_then(|els| els.iter().find(|e| e["element"] == "hero"))
                .map(|e| e["textContrast"].clone())
                .unwrap_or_else(|| panic!("no hero values: {v}"))
        };
        // Whether a contrast record for the heading was measured. Searched
        // structurally rather than compared whole: provenance carries times.
        fn heading_measured(v: &serde_json::Value) -> bool {
            match v {
                serde_json::Value::Object(o) => {
                    (o.get("element") == Some(&serde_json::json!("heading"))
                        && o.get("minRatio").is_some_and(serde_json::Value::is_number))
                        || o.values().any(heading_measured)
                }
                serde_json::Value::Array(a) => a.iter().any(heading_measured),
                _ => false,
            }
        }
        let measured = status(Some(&b), None);
        assert_eq!(measured["status"], "measured", "{measured}");
        assert!(heading_measured(&measured), "{measured}");
        let absent = status(None, None);
        assert_eq!(absent["status"], "unknown", "{absent}");
        assert!(!heading_measured(&absent), "{absent}");
        let others = vec!["hero".to_string()];
        let not_reported = status(Some(&b), Some(&others));
        assert!(
            !heading_measured(&not_reported),
            "ids that leave the heading out must leave it unmeasured: {not_reported}"
        );
    }

    #[test]
    fn the_responses_report_frame_b_its_error_and_the_runner_arm() {
        let (_a, b, _snap) = text_over_image_pair();
        let run = super::super::text_visibility::TextVisibilityRun {
            hide: serde_json::json!({"success": true, "hidden": true}),
            restore: Some(serde_json::json!({"success": true, "hidden": false})),
            page_restored: Some(true),
            warning: None,
        };
        let analyze = serde_json::to_value(
            AnalyzeResponse::of(
                qontinui_vision_core::Analyzer::Layout,
                qontinui_vision_core::AnalyzerResult::checked(None, vec![]),
                None,
                None,
                None,
                chrono::Utc::now(),
            )
            .with_text_hidden(TextHidden {
                frame: Some(b),
                ids: None,
                error: None,
                run: Some(run.clone()),
            }),
        )
        .unwrap();
        assert_eq!(analyze["textHiddenFrame"]["width"], 200, "{analyze}");
        assert_eq!(analyze["textHiddenFrame"]["kind"], "synthetic", "{analyze}");
        assert_eq!(analyze["textVisibility"]["pageRestored"], true, "{analyze}");
        assert!(analyze.get("textHiddenFrameError").is_none(), "{analyze}");

        let assert = serde_json::to_value(
            AssertResponse::of(vec![], None, None, None, chrono::Utc::now()).with_text_hidden(
                TextHidden {
                    error: Some("refused (capability_unavailable_in_build)".into()),
                    run: Some(run),
                    ..Default::default()
                },
            ),
        )
        .unwrap();
        assert!(assert.get("textHiddenFrame").is_none(), "{assert}");
        assert_eq!(
            assert["textHiddenFrameError"],
            "refused (capability_unavailable_in_build)"
        );
        assert_eq!(assert["textVisibility"]["hide"]["hidden"], true, "{assert}");

        // Nothing asked for: none of the three keys is on the wire.
        let plain = serde_json::to_value(AssertResponse::of(
            vec![],
            None,
            None,
            None,
            chrono::Utc::now(),
        ))
        .unwrap();
        for key in ["textHiddenFrame", "textHiddenFrameError", "textVisibility"] {
            assert!(plain.get(key).is_none(), "{key}: {plain}");
        }
    }
}

/// `matches_isolated_render` through the runner (plan
/// 2026-11-13-ui-bridge-matches-isolated-render-assertion, Phase 3): a
/// baseline stored in the durable store, read back the way `vision/assert`
/// reads it, evaluated through the one `EvalContext` construction site.
#[cfg(test)]
mod component_input_tests {
    use super::super::component_baseline_store::{ComponentBaselineStore, StoreError};
    use super::*;
    use qontinui_vision_core::{
        AssertionOutcome, CaptureRect, CaptureRoot, ComponentBaseline, ComponentCapture,
        ComponentCaptureNode, UnknownCode,
    };
    use std::collections::HashMap;

    const NAME: &str = "storybook/DateRangePicker--default@abc123";
    const COMPONENT: &str = "date-range-picker";

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CaptureRect {
        CaptureRect {
            x,
            y,
            width,
            height,
        }
    }

    fn capture(root: CaptureRect, parent: CaptureRect) -> ComponentCapture {
        ComponentCapture {
            schema_version: Some(1),
            source_sha: Some("abc123".to_string()),
            root: Some(CaptureRoot {
                bbox: Some(root),
                parent_content_box: Some(parent),
            }),
            nodes: vec![ComponentCaptureNode {
                path: String::new(),
                tag: "div".to_string(),
                component_name: Some("DateRangePicker".to_string()),
                bbox: Some(rect(0.0, 0.0, root.width, root.height)),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn assertion() -> qontinui_vision_core::Assertion {
        serde_json::from_value(serde_json::json!({
            "type": "matches_isolated_render",
            "component": COMPONENT,
            "baseline": NAME,
        }))
        .unwrap()
    }

    fn store_baseline(store: &ComponentBaselineStore, c: ComponentCapture) {
        store
            .put(&ComponentBaseline {
                name: NAME.to_string(),
                story_id: Some("DateRangePicker--default".to_string()),
                source_sha: None,
                captured_at: Some(chrono::Utc::now()),
                capture: c,
            })
            .unwrap();
    }

    /// What `vision/assert` does with a request carrying `componentCaptures`:
    /// load the named baselines from the store, then evaluate.
    fn assert_via_store(
        store: &ComponentBaselineStore,
        in_situ: ComponentCapture,
    ) -> (
        qontinui_vision_core::AssertionResult,
        HashMap<String, (ComponentBaselineStatus, Option<String>)>,
    ) {
        let assertions = vec![assertion()];
        let pairs = isolated_render_pairs(&assertions);
        assert_eq!(pairs, vec![(COMPONENT.to_string(), NAME.to_string())]);
        let (baselines, status) = load_component_baselines(store, &pairs);
        let captures = HashMap::from([(COMPONENT.to_string(), in_situ)]);
        let mut results = evaluate_assertions(
            &assertions,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&baselines),
            Some(&captures),
        );
        (results.remove(0), status)
    }

    #[test]
    fn stored_baseline_round_trips_to_passed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        let page = rect(100.0, 300.0, 400.0, 40.0);
        store_baseline(&store, capture(page, rect(100.0, 300.0, 400.0, 600.0)));
        let (r, status) = assert_via_store(&store, capture(page, rect(100.0, 300.0, 400.0, 600.0)));
        assert_eq!(r.outcome, AssertionOutcome::Passed, "{:?}", r.detail);
        assert_eq!(status[NAME].0, ComponentBaselineStatus::Loaded);
    }

    #[test]
    fn stored_baseline_round_trips_to_a_failed_size_finding() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        // Isolation: 200 wide in a 400-wide parent; in situ: 1000 in 1000.
        store_baseline(
            &store,
            capture(rect(0.0, 0.0, 200.0, 40.0), rect(0.0, 0.0, 400.0, 40.0)),
        );
        let (r, _) = assert_via_store(
            &store,
            capture(rect(0.0, 0.0, 1000.0, 40.0), rect(0.0, 0.0, 1000.0, 40.0)),
        );
        assert_eq!(r.outcome, AssertionOutcome::Failed, "{:?}", r.detail);
        let report: serde_json::Value =
            serde_json::from_str(r.detail.as_deref().expect("detail")).unwrap();
        let kinds: Vec<&str> = report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["kind"].as_str().unwrap())
            .collect();
        assert!(kinds.contains(&"size"), "{report}");
    }

    #[test]
    fn unregistered_baseline_is_unknown_input_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        let page = rect(0.0, 0.0, 400.0, 40.0);
        let (r, status) = assert_via_store(&store, capture(page, page));
        assert_eq!(r.outcome, AssertionOutcome::Unknown);
        assert_eq!(r.code, Some(UnknownCode::InputMissing));
        assert_eq!(status[NAME].0, ComponentBaselineStatus::NotRegistered);
    }

    #[test]
    fn missing_in_situ_capture_is_unknown_input_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        let page = rect(0.0, 0.0, 400.0, 40.0);
        store_baseline(&store, capture(page, page));
        let assertions = vec![assertion()];
        let (baselines, _) = load_component_baselines(&store, &isolated_render_pairs(&assertions));
        let empty = HashMap::new();
        let r = evaluate_assertions(
            &assertions,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&baselines),
            Some(&empty),
        );
        assert_eq!(r[0].outcome, AssertionOutcome::Unknown);
        assert_eq!(r[0].code, Some(UnknownCode::InputMissing));
    }

    /// The store is durable: a fresh instance over the same root — what a
    /// restarted runner builds — reads the baseline back and still decides.
    #[test]
    fn a_restarted_store_still_decides() {
        let tmp = tempfile::tempdir().unwrap();
        let page = rect(10.0, 10.0, 300.0, 40.0);
        let parent = rect(10.0, 10.0, 300.0, 400.0);
        store_baseline(
            &ComponentBaselineStore::under_vision_cache_root(tmp.path()),
            capture(page, parent),
        );
        let restarted = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        let (r, _) = assert_via_store(&restarted, capture(page, parent));
        assert_eq!(r.outcome, AssertionOutcome::Passed, "{:?}", r.detail);
    }

    #[test]
    fn an_unsafe_baseline_name_reads_as_unreadable_not_a_crash() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        let bad = format!("evil\n{}", "x".repeat(10));
        let (_, status) = load_component_baselines(&store, &[(COMPONENT.to_string(), bad.clone())]);
        assert_eq!(status[&bad].0, ComponentBaselineStatus::Unreadable);
        assert!(matches!(store.get(&bad), Err(StoreError::InvalidName(_))));
    }

    #[test]
    fn the_assert_request_accepts_component_captures() {
        let req: AssertRequest = serde_json::from_value(serde_json::json!({
            "assertions": [{"type":"matches_isolated_render","component":COMPONENT,"baseline":NAME}],
            "componentCaptures": {
                COMPONENT: {
                    "schemaVersion": 1,
                    "root": {"bbox": {"x":0,"y":0,"width":10,"height":10}},
                    "nodes": [],
                    "someFutureField": true
                }
            }
        }))
        .unwrap();
        let captures = req.component_captures.expect("componentCaptures parsed");
        assert!(captures[COMPONENT].root_bbox().is_some());
    }

    #[test]
    fn capture_answers_parse_from_every_shape() {
        let cap = serde_json::json!({"schemaVersion":1,"root":{"bbox":{"x":0,"y":0,"width":5,"height":5}}});
        // Flat (the runner's IPC answer) and enveloped (the SDK route).
        assert!(capture_from_answer(&cap).unwrap().root_bbox().is_some());
        let env = serde_json::json!({"success": true, "data": cap});
        assert!(capture_from_answer(&env).unwrap().root_bbox().is_some());
        // The SDK's typed refusal, enveloped and flattened.
        let refused = serde_json::json!({
            "success": false, "error": "component_capture_refused",
            "data": {"error": "component_capture_refused", "reason": "no_mounted_elements"}
        });
        assert_eq!(
            capture_from_answer(&refused).unwrap_err(),
            "component_capture_refused: no_mounted_elements"
        );
        let flattened = serde_json::json!({
            "success": false, "error": "component_capture_refused", "reason": "not_found"
        });
        assert_eq!(
            capture_from_answer(&flattened).unwrap_err(),
            "component_capture_refused: not_found"
        );
    }

    /// Props are opt-in on the capture routes, so only a component some
    /// assertion compares props for is fetched with `props=true`.
    #[test]
    fn props_are_requested_only_for_compare_props_components() {
        let assertions: Vec<qontinui_vision_core::Assertion> =
            serde_json::from_value(serde_json::json!([
                {"type":"matches_isolated_render","component":"a","baseline":"x"},
                {"type":"matches_isolated_render","component":"b","baseline":"y",
                 "compare_props":true},
                {"type":"no_clipping"}
            ]))
            .unwrap();
        let wants = components_needing_props(&assertions);
        assert!(wants.contains("b"));
        assert!(!wants.contains("a"));
        assert_eq!(isolated_render_pairs(&assertions).len(), 2);

        use super::super::misc::props_opt_in;
        assert!(props_opt_in(Some("true")));
        assert!(props_opt_in(Some("1")));
        assert!(!props_opt_in(Some("false")));
        assert!(!props_opt_in(None));
    }

    #[test]
    fn the_ipc_capture_refusal_maps_to_the_sdk_statuses() {
        use super::super::misc::capture_refusal;
        let not_found = serde_json::json!({
            "success": false, "error": "component_capture_refused", "reason": "not_found"
        });
        let r = capture_refusal(&not_found).unwrap();
        assert_eq!((r.reason, r.status), ("not_found", StatusCode::NOT_FOUND));
        let unmounted = serde_json::json!({
            "success": false, "error": "component_capture_refused",
            "data": {"reason": "no_mounted_elements", "message": "nothing mounted"}
        });
        let r = capture_refusal(&unmounted).unwrap();
        assert_eq!(
            (r.reason, r.status),
            ("no_mounted_elements", StatusCode::UNPROCESSABLE_ENTITY)
        );
        assert_eq!(r.message.as_deref(), Some("nothing mounted"));
        assert_eq!(
            capture_refusal(&serde_json::json!({"success": false, "error": "other"})),
            None
        );
        assert_eq!(
            capture_refusal(&serde_json::json!({"schemaVersion": 1})),
            None
        );
    }

    /// The relayed form a WebSocket wrapper answers with — the reason encoded
    /// in the message — reads as the same refusal, inside an answer or as a
    /// wrapper failure, and the envelope keeps `reason` at the top level.
    #[test]
    fn a_relayed_capture_refusal_is_a_refusal_not_a_capture() {
        use super::super::misc::{capture_refusal, capture_refusal_from_dispatch};
        use crate::mcp::app_dispatch::DispatchError;
        use crate::mcp::command_relay::{CommandRelayError, WrapperFailure};

        let inner = serde_json::json!({
            "success": false,
            "error": "component_capture_refused:not_found: no component 'x' is registered",
            "reason": "not_found",
            "code": "UB-ELEM-NOT-FOUND",
        });
        let r = capture_refusal(&inner).unwrap();
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.message.as_deref(), Some("no component 'x' is registered"));
        assert!(capture_from_answer(&inner)
            .unwrap_err()
            .starts_with("component_capture_refused: not_found"));

        let ws = DispatchError::WebSocket(CommandRelayError::WrapperError(WrapperFailure {
            code: Some("HANDLER_ERROR".to_string()),
            message: "component_capture_refused:no_mounted_elements: unmounted".to_string(),
            retryable: None,
        }));
        let r = capture_refusal_from_dispatch(&ws).unwrap();
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        let body = r.body();
        assert_eq!(body["error"], "component_capture_refused");
        assert_eq!(body["reason"], "no_mounted_elements");
        assert_eq!(body["code"], "UB-OBS-INPUT-MISSING");
        assert_eq!(body["data"]["reason"], "no_mounted_elements");

        // An HTTP app's answered refusal keeps only `error` as the message:
        // the reason comes back from the SDK code, else the status.
        let http = |code: Option<&str>, status: u16| DispatchError::AppAnswered {
            url: "http://app/ui-bridge/control/component/x/capture".to_string(),
            status,
            error: "component_capture_refused".to_string(),
            code: code.map(str::to_string),
            retryable: None,
        };
        let by_code = capture_refusal_from_dispatch(&http(Some("UB-ELEM-NOT-FOUND"), 500)).unwrap();
        assert_eq!(by_code.reason, "not_found");
        let by_status = capture_refusal_from_dispatch(&http(None, 422)).unwrap();
        assert_eq!(by_status.reason, "no_mounted_elements");
        assert_eq!(capture_refusal_from_dispatch(&http(None, 500)), None);
        assert_eq!(
            capture_refusal_from_dispatch(&DispatchError::NotConnected),
            None
        );
    }

    /// A device answer that is not a capture is never one: an SDK without the
    /// route answering 404 `{"error": …}`, any other non-2xx, or a 2xx body
    /// with no capture shape. A refusal names its reason at any status.
    #[test]
    fn a_non_capture_device_answer_is_an_error_not_a_fetched_capture() {
        use reqwest::StatusCode as S;
        let no_route = serde_json::json!({"error": "Not Found"});
        let e = device_capture_answer(S::NOT_FOUND, &no_route).unwrap_err();
        assert!(e.contains("404"), "{e}");
        assert!(device_capture_answer(S::BAD_GATEWAY, &serde_json::json!({})).is_err());
        let e = device_capture_answer(S::OK, &serde_json::json!({"ok": true})).unwrap_err();
        assert!(e.contains("not a ComponentCapture"), "{e}");
        assert!(capture_from_answer(&serde_json::Value::Null).is_err());
        assert!(capture_from_answer(&serde_json::json!({"success": true, "data": null})).is_err());

        let refused = serde_json::json!({
            "success": false, "error": "component_capture_refused", "reason": "not_found"
        });
        let e = device_capture_answer(S::NOT_FOUND, &refused).unwrap_err();
        assert!(e.starts_with("component_capture_refused: not_found"), "{e}");

        let page = rect(0.0, 0.0, 10.0, 10.0);
        let ok = serde_json::json!({
            "success": true, "data": serde_json::to_value(capture(page, page)).unwrap()
        });
        assert!(device_capture_answer(S::OK, &ok).is_ok());
    }

    /// The three component-baseline store handlers, mounted on their own state.
    fn store_router(dir: &std::path::Path) -> axum::Router {
        use super::super::component_baseline_store::ComponentBaselines;
        axum::Router::new()
            .route(
                "/ui-bridge/vision/component-baseline",
                axum::routing::post(vision_component_baseline_store_handler)
                    .get(vision_component_baseline_get_handler),
            )
            .route(
                "/ui-bridge/vision/component-baselines",
                get(vision_component_baselines_list_handler),
            )
            .with_state(ComponentBaselines(Arc::new(
                ComponentBaselineStore::under_vision_cache_root(dir),
            )))
    }

    async fn call(
        router: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                axum::body::Body::from(b.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let resp = router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn the_store_handlers_refuse_a_missing_name() {
        let tmp = tempfile::tempdir().unwrap();
        let router = store_router(tmp.path());
        let cap = serde_json::to_value(capture(
            rect(0.0, 0.0, 10.0, 10.0),
            rect(0.0, 0.0, 10.0, 10.0),
        ))
        .unwrap();
        let (status, _) = call(
            &router,
            "POST",
            "/ui-bridge/vision/component-baseline",
            Some(serde_json::json!({ "capture": cap })),
        )
        .await;
        // A body missing a field is the envelope's shape error: 422, with the
        // request's hints (`envelope_422`). A missing query name is a 400.
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(&router, "GET", "/ui-bridge/vision/component-baseline", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_store_handlers_round_trip_and_list() {
        let tmp = tempfile::tempdir().unwrap();
        let router = store_router(tmp.path());
        let cap = serde_json::to_value(capture(
            rect(0.0, 0.0, 10.0, 10.0),
            rect(0.0, 0.0, 10.0, 10.0),
        ))
        .unwrap();
        let (status, body) = call(
            &router,
            "POST",
            "/ui-bridge/vision/component-baseline",
            Some(serde_json::json!({
                "name": NAME, "storyId": "DateRangePicker--default", "capture": cap
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["name"], NAME);

        let uri = format!(
            "/ui-bridge/vision/component-baseline?name={}",
            urlencoding::encode(NAME)
        );
        let (status, body) = call(&router, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["name"], NAME);
        assert_eq!(body["data"]["capture"]["schemaVersion"], 1);

        let (status, _) = call(
            &router,
            "GET",
            "/ui-bridge/vision/component-baseline?name=storybook%2Fnone%40x",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = call(
            &router,
            "GET",
            "/ui-bridge/vision/component-baselines",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<&str> = body["data"]["baselines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["name"].as_str())
            .collect();
        assert_eq!(names, vec![NAME]);
    }

    /// A fetcher that records each call and answers with `answer`.
    fn recording_fetch(
        calls: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
        answer: ComponentCapture,
    ) -> impl Fn(
        String,
        bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ComponentCapture, String>> + Send>,
    > {
        move |component, props| {
            calls.lock().unwrap().push((component, props));
            let answer = answer.clone();
            Box::pin(async move { Ok(answer) })
        }
    }

    /// A supplied capture is used as-is, and a component whose baseline did
    /// not load is never fetched: no network at all for either.
    #[tokio::test]
    async fn supplied_captures_and_missing_baselines_fetch_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(ComponentBaselineStore::under_vision_cache_root(tmp.path()));
        let assertions: Vec<qontinui_vision_core::Assertion> =
            serde_json::from_value(serde_json::json!([
                {"type":"matches_isolated_render","component":COMPONENT,"baseline":NAME},
                {"type":"matches_isolated_render","component":"other","baseline":"missing@x"}
            ]))
            .unwrap();
        let page = rect(0.0, 0.0, 10.0, 10.0);
        let supplied = HashMap::from([(COMPONENT.to_string(), capture(page, page))]);
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (baselines, captures, reports) = gather_component_inputs_with(
            store,
            &assertions,
            Some(supplied),
            recording_fetch(calls.clone(), capture(page, page)),
        )
        .await;
        assert!(calls.lock().unwrap().is_empty(), "nothing may be fetched");
        assert!(baselines.unwrap().is_empty());
        assert!(captures.unwrap().contains_key(COMPONENT));
        assert_eq!(reports.len(), 2);
        assert_eq!(
            reports[0].baseline_status,
            ComponentBaselineStatus::NotRegistered
        );
        assert_eq!(reports[0].capture, ComponentCaptureSource::Supplied);
        assert_eq!(reports[1].capture, ComponentCaptureSource::NotNeeded);
        assert!(reports[1].capture_error.is_some());
    }

    /// Only components a loaded baseline needs are fetched, with props only
    /// where an assertion compares them, and no more than the per-request cap.
    #[tokio::test]
    async fn fetches_are_needed_only_and_capped() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ComponentBaselineStore::under_vision_cache_root(tmp.path());
        let page = rect(0.0, 0.0, 10.0, 10.0);
        store_baseline(&store, capture(page, page));
        let n = MAX_COMPONENT_CAPTURE_FETCHES + 2;
        let assertions: Vec<qontinui_vision_core::Assertion> = (0..n)
            .map(|i| {
                serde_json::from_value(serde_json::json!({
                    "type": "matches_isolated_render",
                    "component": format!("c{i}"),
                    "baseline": NAME,
                    "compare_props": i == 0,
                }))
                .unwrap()
            })
            .collect();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (_, captures, reports) = gather_component_inputs_with(
            Arc::new(store),
            &assertions,
            None,
            recording_fetch(calls.clone(), capture(page, page)),
        )
        .await;
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), MAX_COMPONENT_CAPTURE_FETCHES);
        assert!(calls.contains(&("c0".to_string(), true)));
        assert!(calls.contains(&("c1".to_string(), false)));
        assert_eq!(captures.unwrap().len(), MAX_COMPONENT_CAPTURE_FETCHES);
        let over: Vec<&str> = reports
            .iter()
            .filter(|r| r.capture == ComponentCaptureSource::OverLimit)
            .map(|r| r.component.as_str())
            .collect();
        assert_eq!(over.len(), 2, "{reports:?}");
        assert!(reports
            .iter()
            .take(MAX_COMPONENT_CAPTURE_FETCHES)
            .all(|r| r.capture == ComponentCaptureSource::Fetched));
    }
}

/// Plan `2026-09-20-ui-bridge-observations-distinguish-cannot-see-from-not-present-and-carry-provenance`,
/// Phase 2: the four vision observation routes answer the `Observation`
/// envelope. Each test here fails on the pre-change code (which had no
/// envelope, answered a model failure as a 500, and carried no times).
#[cfg(test)]
mod observation_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_time() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-09-30T10:00:00Z")
            .expect("fixed time")
            .with_timezone(&chrono::Utc)
    }

    fn image(observed_at: chrono::DateTime<chrono::Utc>) -> CapturedImage {
        let frame = Frame::from_rgba(
            RgbaImage::new(2, 2),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Synthetic,
                scale_factor: 1.0,
                captured_at: observed_at,
                capture_backend: None,
            },
        );
        let mut source = frame_source_projection(&frame);
        source.insert("target".into(), Value::Null);
        source.insert("crop".into(), Value::Null);
        CapturedImage {
            png: vec![0x89, b'P', b'N', b'G'],
            observed_at,
            source,
        }
    }

    /// A chat-completions stub answering every call with `content`, counting
    /// calls in `hits`.
    async fn stub_model(content: &'static str, hits: Arc<AtomicUsize>) -> String {
        let app: Router = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "choices": [{ "message": { "content": content } }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    /// An endpoint nothing listens on: bind an ephemeral port, then release it.
    fn closed_port_endpoint() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = l.local_addr().expect("addr");
        drop(l);
        format!("http://{addr}")
    }

    async fn extract_against(endpoint: &str, min_conf: f64) -> Observation<ExtractValue> {
        let client = OcrClient::new(endpoint, "paddleocr");
        run_extract(&client, Ok(image(sample_time())), min_conf).await
    }

    fn envelope_wire<T: Serialize>(obs: &Observation<T>) -> serde_json::Value {
        serde_json::to_value(ApiResponse::success(obs)).expect("serialize")["data"].clone()
    }

    /// Every provenance key is always present — `null` is a statement.
    fn assert_full_provenance(v: &serde_json::Value) {
        let p = v["provenance"]
            .as_object()
            .unwrap_or_else(|| panic!("provenance must be an object: {v}"));
        let keys: std::collections::BTreeSet<&str> = p.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "cache",
                "confidence",
                "coverage",
                "evaluatedAt",
                "observedAt",
                "producer",
                "source"
            ]
            .into_iter()
            .collect(),
            "a provenance key was dropped or renamed: {v}"
        );
    }

    /// The OCR endpoint is a closed port: `unknown{producer_failed}` with NO
    /// `value` key, inside a success envelope (an unknown is an answer) —
    /// where it used to be a 500 with prose.
    #[tokio::test]
    async fn closed_ocr_port_is_unknown_producer_failed_with_no_value() {
        let obs = extract_against(&closed_port_endpoint(), 0.5).await;
        let resp = serde_json::to_value(ApiResponse::success(&obs)).expect("serialize");
        assert_eq!(resp["success"], true, "an unknown is an answer: {resp}");
        let v = &resp["data"];
        assert_eq!(v["status"], "unknown");
        assert_eq!(v["unknown"]["code"], "producer_failed");
        assert!(
            v.get("value").is_none(),
            "no `value` key on an unknown: {v}"
        );
        assert_eq!(v["provenance"]["producer"]["id"], EXTRACT_PRODUCER_ID);
        assert_eq!(
            v["provenance"]["observedAt"], "2026-09-30T10:00:00Z",
            "the frame WAS sampled; only the model failed"
        );
        assert_full_provenance(v);
    }

    /// No text and "every block under the floor" were one wire shape
    /// (`blocks: []`); they must now differ: `absent` vs
    /// `unknown{below_confidence_floor}`.
    #[tokio::test]
    async fn extract_no_blocks_is_absent() {
        let none = stub_model("[]", Arc::new(AtomicUsize::new(0))).await;
        let absent = envelope_wire(&extract_against(&none, 0.5).await);
        assert_eq!(absent["status"], "absent", "{absent}");
        assert!(absent.get("value").is_none());
        assert!(absent.get("unknown").is_none());
        assert_eq!(
            absent["provenance"]["coverage"],
            serde_json::json!({"considered": 1, "measured": 1, "unmeasured": []}),
            "absent rests on the one region the model read in full"
        );
        assert_full_provenance(&absent);
    }

    #[tokio::test]
    async fn extract_all_blocks_below_min_confidence_is_unknown_below_confidence_floor() {
        let low = stub_model(
            r#"[{"bbox":{"x":0,"y":0,"w":10,"h":10},"text":"Save","confidence":0.1},
                {"bbox":{"x":0,"y":20,"w":10,"h":10},"text":"Cancel","confidence":0.1}]"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let floor = envelope_wire(&extract_against(&low, 0.5).await);
        assert_eq!(floor["status"], "unknown", "{floor}");
        assert_eq!(floor["unknown"]["code"], "below_confidence_floor");
        assert!(floor.get("value").is_none());
        assert_eq!(
            floor["provenance"]["coverage"],
            serde_json::json!({
                "considered": 2,
                "measured": 0,
                "unmeasured": [{"dimension": "text", "count": 2, "code": "below_confidence_floor"}]
            })
        );

        // With the floor lowered, the same two blocks are measured and none
        // is dropped — the unknown really was the floor's doing.
        let lowered = envelope_wire(&extract_against(&low, 0.05).await);
        assert_eq!(lowered["status"], "measured");
        assert_eq!(lowered["value"]["dropped"]["belowConfidence"], 0);
        assert_eq!(lowered["value"]["blocks"].as_array().map(Vec::len), Some(2));

        // Partly under the floor: measured, degraded, and counted.
        let mixed = stub_model(
            r#"[{"bbox":{"x":0,"y":0,"w":10,"h":10},"text":"Save","confidence":0.9},
                {"bbox":{"x":0,"y":20,"w":10,"h":10},"text":"Cancel","confidence":0.1}]"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let degraded = envelope_wire(&extract_against(&mixed, 0.5).await);
        assert_eq!(degraded["status"], "measured");
        assert_eq!(degraded["value"]["dropped"]["belowConfidence"], 1);
        assert_eq!(degraded["value"]["aggregateText"], "Save");
        assert_eq!(degraded["provenance"]["confidence"], 0.9);
        assert_eq!(
            degraded["provenance"]["coverage"]["unmeasured"][0]["count"],
            1
        );
    }

    /// A reply that is not the JSON the model was asked for is the MODEL's
    /// failure, typed as such.
    #[tokio::test]
    async fn unparseable_ocr_reply_is_model_reply_unparseable() {
        let endpoint = stub_model("not json", Arc::new(AtomicUsize::new(0))).await;
        let v = envelope_wire(&extract_against(&endpoint, 0.5).await);
        assert_eq!(v["status"], "unknown");
        assert_eq!(v["unknown"]["code"], "model_reply_unparseable");
        assert!(v.get("value").is_none());
    }

    /// A capture that was attempted and failed is `producer_failed` (the
    /// detail names the capture), with no sample time — nothing was sampled.
    #[tokio::test]
    async fn extract_producer_failure_is_unknown_producer_failed() {
        let client = OcrClient::new(closed_port_endpoint(), "paddleocr");
        let v = envelope_wire(
            &run_extract(
                &client,
                Err("Runner window not found".to_string().into()),
                0.5,
            )
            .await,
        );
        assert_eq!(v["status"], "unknown");
        assert_eq!(v["unknown"]["code"], "producer_failed");
        assert!(v["unknown"]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("frame capture failed")));
        assert!(v["provenance"]["observedAt"].is_null());
        assert!(v["provenance"]["evaluatedAt"].is_string());
        assert_full_provenance(&v);
    }

    /// Frame-source failures are classified by VARIANT: an unreachable app is
    /// `app_unreachable`, a failed capture `producer_failed`, and a target
    /// that does not resolve keeps its typed non-2xx refusal on the model
    /// routes (it is the request that is wrong).
    #[test]
    fn frame_source_failures_classify_by_variant() {
        use super::super::vision_frame_source::FrameSourceError as E;
        let unreachable = E::Unreachable {
            message: "app 'x' did not answer".into(),
            code: "APP_UNREACHABLE",
            retryable: None,
        };
        match frame_source_failure(&unreachable) {
            CaptureFailure::Unknown(u) => {
                assert_eq!(u.code, UnknownCode::AppUnreachable);
                assert!(u.detail.starts_with("APP_UNREACHABLE: "), "{}", u.detail);
            }
            CaptureFailure::Request(_) => panic!("an unreachable app is not a bad request"),
        }
        match frame_source_failure(&E::RunnerCapture("xcap: boom".into())) {
            CaptureFailure::Unknown(u) => assert_eq!(u.code, UnknownCode::ProducerFailed),
            CaptureFailure::Request(_) => panic!("a failed capture is not a bad request"),
        }
        match frame_source_failure(&E::UnknownTarget("phone".into())) {
            CaptureFailure::Request(rejection) => assert_eq!(rejection.0, StatusCode::BAD_REQUEST),
            CaptureFailure::Unknown(_) => panic!("an unknown target is the caller's error"),
        }
        // On the soft-failing frame observation (analyze/assert) the same
        // unknown target is a missing input, never `producer_failed`.
        assert_eq!(
            frame_source_unknown(&E::UnknownTarget("phone".into())).code,
            UnknownCode::InputMissing
        );
    }

    /// Every answer that LOOKED carries both times: `observedAt` (the frame's
    /// capture time) and `evaluatedAt` (when the producer ran) — on extract
    /// measured and absent, on describe, and on the analyze/assert frame.
    #[tokio::test]
    async fn every_successful_response_carries_observed_at_and_evaluated_at() {
        let some = stub_model(
            r#"[{"bbox":{"x":0,"y":0,"w":10,"h":10},"text":"Save","confidence":0.9}]"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let none = stub_model("[]", Arc::new(AtomicUsize::new(0))).await;
        let prose = stub_model("A login form.", Arc::new(AtomicUsize::new(0))).await;
        let answers = [
            envelope_wire(&extract_against(&some, 0.5).await),
            envelope_wire(&extract_against(&none, 0.5).await),
            envelope_wire(
                &run_describe(
                    &VlmClient::new(prose, "vlm"),
                    Ok(image(sample_time())),
                    None,
                    256,
                )
                .await,
            ),
        ];
        for v in &answers {
            assert_ne!(v["status"], "unknown", "{v}");
            assert_eq!(v["provenance"]["observedAt"], "2026-09-30T10:00:00Z", "{v}");
            let evaluated = v["provenance"]["evaluatedAt"]
                .as_str()
                .unwrap_or_else(|| panic!("evaluatedAt must be a string: {v}"));
            let evaluated = chrono::DateTime::parse_from_rfc3339(evaluated).expect("rfc3339");
            assert!(evaluated >= sample_time(), "evaluated after observed: {v}");
            assert_full_provenance(v);
        }

        let frame = Frame::from_rgba(
            RgbaImage::new(2, 2),
            FrameSource {
                kind: qontinui_vision_core::FrameSourceKind::Synthetic,
                scale_factor: 1.0,
                captured_at: sample_time(),
                capture_backend: None,
            },
        );
        let analyze = serde_json::to_value(AnalyzeResponse::of(
            qontinui_vision_core::Analyzer::Color,
            qontinui_vision_core::AnalyzerResult::checked(None, vec![]),
            Some(&frame),
            None,
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");
        let assert = serde_json::to_value(AssertResponse::of(
            vec![],
            None,
            Some(&frame),
            None,
            chrono::Utc::now(),
        ))
        .expect("serialize");
        for v in [&analyze, &assert] {
            assert_full_provenance(v);
            assert_full_provenance(&v["frame"]);
            assert_eq!(v["frame"]["status"], "measured", "{v}");
            assert_eq!(
                v["frame"]["provenance"]["observedAt"],
                "2026-09-30T10:00:00Z"
            );
            assert_eq!(v["provenance"]["observedAt"], "2026-09-30T10:00:00Z");
            assert!(v["provenance"]["evaluatedAt"].is_string());
            assert!(v.get("frameError").is_none() && v.get("allPassed").is_none());
        }
    }

    /// Two identical extract calls: the second is served from the cache, says
    /// so, states WHEN it was stored, and keeps the FIRST call's `observedAt`
    /// — the model is not called again.
    #[tokio::test]
    async fn cache_hit_reports_its_stored_age_and_the_original_observed_at() {
        let hits = Arc::new(AtomicUsize::new(0));
        let endpoint = stub_model(
            r#"[{"bbox":{"x":0,"y":0,"w":10,"h":10},"text":"Save","confidence":0.9}]"#,
            hits.clone(),
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let cache =
            qontinui_vision_core::VisionCache::new(dir.path(), 8 * 1024 * 1024).expect("cache");
        let key = qontinui_vision_core::sha256_of(b"v=2|extract|test");
        let client = OcrClient::new(endpoint, "paddleocr");

        let call = || async {
            serve_cached_observation::<_, std::convert::Infallible, _, _>(
                &cache,
                &key,
                false,
                "vision/extract",
                answer_is_cacheable,
                || async {
                    // A fresh sample time per call: a second call that re-ran
                    // capture would carry a different observedAt.
                    Ok(run_extract(&client, Ok(image(chrono::Utc::now())), 0.5).await)
                },
            )
            .await
            .expect("infallible")
        };

        let first = envelope_wire(&call().await);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let second = envelope_wire(&call().await);

        assert_eq!(first["status"], "measured");
        assert_eq!(
            first["provenance"]["cache"],
            serde_json::json!({"hit": false, "storedAt": null, "keyInputs": ["mutation_id", "request"]})
        );
        assert_eq!(second["provenance"]["cache"]["hit"], true);
        let stored_at = second["provenance"]["cache"]["storedAt"]
            .as_str()
            .unwrap_or_else(|| panic!("a hit states when its entry was stored: {second}"));
        let stored_at = chrono::DateTime::parse_from_rfc3339(stored_at).expect("rfc3339");
        let observed_at = chrono::DateTime::parse_from_rfc3339(
            first["provenance"]["observedAt"]
                .as_str()
                .expect("observedAt"),
        )
        .expect("rfc3339");
        assert!(stored_at >= observed_at, "stored after it was observed");
        assert_eq!(
            second["provenance"]["observedAt"], first["provenance"]["observedAt"],
            "a hit carries the ORIGINAL observation time, not the time it was served"
        );
        assert_eq!(second["value"], first["value"]);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the model ran once");
    }

    /// An `unknown` is never cached: a failure to look must not keep being
    /// served after its cause has gone.
    #[tokio::test]
    async fn an_unknown_answer_is_not_cached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache =
            qontinui_vision_core::VisionCache::new(dir.path(), 8 * 1024 * 1024).expect("cache");
        let key = qontinui_vision_core::sha256_of(b"v=2|extract|unknown");
        let client = OcrClient::new(closed_port_endpoint(), "paddleocr");
        let _ = serve_cached_observation::<_, std::convert::Infallible, _, _>(
            &cache,
            &key,
            false,
            "vision/extract",
            answer_is_cacheable,
            || async { Ok(run_extract(&client, Ok(image(sample_time())), 0.5).await) },
        )
        .await;
        assert_eq!(cache.stats().entries, 0);
    }

    /// Describe: prose-only is an `absent` twin, an invalid twin is
    /// `unknown{model_reply_unparseable}` — the two used to be one omitted
    /// key — and the caption stands in both. A model failure is
    /// `producer_failed`.
    #[tokio::test]
    async fn describe_keeps_prose_only_and_invalid_twin_apart() {
        let prose = stub_model("A login form.", Arc::new(AtomicUsize::new(0))).await;
        let v = envelope_wire(
            &run_describe(
                &VlmClient::new(prose, "vlm"),
                Ok(image(sample_time())),
                None,
                256,
            )
            .await,
        );
        assert_eq!(v["status"], "measured");
        assert_eq!(v["value"]["description"], "A login form.");
        assert_eq!(v["value"]["structured"]["status"], "absent");
        assert!(v["provenance"]["source"]["tokens"].is_null());
        assert_eq!(v["provenance"]["source"]["model"], "vlm");
        assert_full_provenance(&v);
        assert_full_provenance(&v["value"]["structured"]);

        let invalid = stub_model(
            r#"{"description":"d","structured":{"layout":"sidebar","confidence":0.8}}"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let v = envelope_wire(
            &run_describe(
                &VlmClient::new(invalid, "vlm"),
                Ok(image(sample_time())),
                None,
                256,
            )
            .await,
        );
        assert_eq!(v["status"], "measured");
        assert_eq!(v["value"]["structured"]["status"], "unknown");
        assert_eq!(
            v["value"]["structured"]["unknown"]["code"],
            "model_reply_unparseable"
        );

        let failed = envelope_wire(
            &run_describe(
                &VlmClient::new(closed_port_endpoint(), "vlm"),
                Ok(image(sample_time())),
                None,
                256,
            )
            .await,
        );
        assert_eq!(failed["status"], "unknown");
        assert_eq!(failed["unknown"]["code"], "producer_failed");
        assert_eq!(failed["provenance"]["producer"]["id"], DESCRIBE_PRODUCER_ID);
    }

    /// Anti-narrowing pins for the extract value: the exhaustive destructures
    /// break the build when a field is ADDED; the exact key sets break the
    /// test when one is DROPPED or renamed on the wire.
    #[tokio::test]
    async fn extract_value_reaches_the_wire_field_for_field() {
        let endpoint = stub_model(
            r#"[{"bbox":{"x":1,"y":2,"w":3,"h":4},"text":"Save","confidence":0.9}]"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let obs = extract_against(&endpoint, 0.5).await;
        let ExtractValue {
            blocks: _,
            aggregate_text: _,
            dropped: _,
        } = obs.value().expect("measured");
        let vision_ai::DroppedBlocks {
            below_confidence: _,
            empty_text: _,
            deduplicated: _,
        } = obs.value().expect("measured").dropped;
        let v = envelope_wire(&obs);
        let keys = |x: &serde_json::Value| -> std::collections::BTreeSet<String> {
            x.as_object()
                .unwrap_or_else(|| panic!("object expected: {x}"))
                .keys()
                .cloned()
                .collect()
        };
        let set = |ks: &[&str]| -> std::collections::BTreeSet<String> {
            ks.iter().map(|k| (*k).to_string()).collect()
        };
        assert_eq!(keys(&v), set(&["provenance", "status", "value"]));
        assert_eq!(
            keys(&v["value"]),
            set(&["aggregateText", "blocks", "dropped"])
        );
        assert_eq!(
            keys(&v["value"]["dropped"]),
            set(&["belowConfidence", "deduplicated", "emptyText"])
        );
        assert_eq!(
            keys(&v["provenance"]["source"]),
            set(&[
                "captureBackend",
                "capturedAt",
                "crop",
                "height",
                "kind",
                "model",
                "scaleFactor",
                "target",
                "width"
            ])
        );
    }

    /// The fixed outcome precedence failed > unknown > passed, and the
    /// assertion coverage that names each unknown's code.
    #[test]
    fn assert_outcome_follows_failed_over_unknown_over_passed() {
        use qontinui_vision_core::AssertionOutcome as O;
        let r = |outcome: O| qontinui_vision_core::AssertionResult {
            passed: outcome == O::Passed,
            outcome,
            code: (outcome == O::Unknown).then_some(UnknownCode::InputMissing),
            detail: None,
            assertion: qontinui_vision_core::Assertion::NoOverlap {
                elements: ["a".to_string(), "b".to_string()],
                tolerance_px: None,
            },
            confidence: None,
        };
        let wire = |rs: Vec<qontinui_vision_core::AssertionResult>| {
            serde_json::to_value(AssertResponse::of(rs, None, None, None, sample_time()))
                .expect("serialize")
        };
        let v = wire(vec![r(O::Passed), r(O::Unknown), r(O::Failed)]);
        assert_eq!(v["outcome"], "failed");
        assert_eq!(
            v["outcomeCounts"],
            serde_json::json!({"passed": 1, "failed": 1, "unknown": 1})
        );
        assert_eq!(
            v["provenance"]["coverage"],
            serde_json::json!({
                "considered": 3,
                "measured": 2,
                "unmeasured": [{"dimension": "assertion", "count": 1, "code": "input_missing"}]
            })
        );
        assert_eq!(v["provenance"]["producer"]["id"], "vision-core/assertions");
        assert_eq!(
            wire(vec![r(O::Passed), r(O::Unknown)])["outcome"],
            "unknown"
        );
        assert_eq!(wire(vec![r(O::Passed), r(O::Passed)])["outcome"], "passed");
        assert_eq!(wire(vec![])["outcome"], "unknown");
    }
    /// Describe through the cache, the way the handler calls it.
    async fn describe_cached(
        cache: &qontinui_vision_core::VisionCache,
        key: &[u8; 32],
        client: &VlmClient,
    ) -> serde_json::Value {
        envelope_wire(
            &serve_cached_observation::<_, std::convert::Infallible, _, _>(
                cache,
                key,
                false,
                "vision/describe",
                describe_is_cacheable,
                || async {
                    Ok(run_describe(client, Ok(image(chrono::Utc::now())), None, 256).await)
                },
            )
            .await
            .expect("infallible"),
        )
    }

    /// A `measured` describe whose nested `structured` twin is `unknown` is a
    /// partial failure to look: it must not be cached, or the botched twin
    /// would be served for this key until the page mutates.
    #[tokio::test]
    async fn a_measured_describe_with_an_unknown_twin_is_not_cached() {
        let hits = Arc::new(AtomicUsize::new(0));
        let invalid = stub_model(
            r#"{"description":"d","structured":{"layout":"sidebar","confidence":0.8}}"#,
            hits.clone(),
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let cache =
            qontinui_vision_core::VisionCache::new(dir.path(), 8 * 1024 * 1024).expect("cache");
        let key = qontinui_vision_core::sha256_of(b"v=2|describe|invalid-twin");
        let client = VlmClient::new(invalid, "vlm");

        let first = describe_cached(&cache, &key, &client).await;
        assert_eq!(first["status"], "measured");
        assert_eq!(first["value"]["structured"]["status"], "unknown");
        assert_eq!(cache.stats().entries, 0, "nothing stored: {first}");
        let second = describe_cached(&cache, &key, &client).await;
        assert_eq!(second["provenance"]["cache"]["hit"], false);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "the model ran again");
    }

    /// The describe cache path: a prose-only answer (twin `absent`) IS cached,
    /// and the hit round-trips the nested observation with its stored age and
    /// the original `observedAt`.
    #[tokio::test]
    async fn describe_cache_hit_round_trips_the_nested_structured_observation() {
        let hits = Arc::new(AtomicUsize::new(0));
        let prose = stub_model("A login form.", hits.clone()).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let cache =
            qontinui_vision_core::VisionCache::new(dir.path(), 8 * 1024 * 1024).expect("cache");
        let key = qontinui_vision_core::sha256_of(b"v=2|describe|prose");
        let client = VlmClient::new(prose, "vlm");

        let first = describe_cached(&cache, &key, &client).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let second = describe_cached(&cache, &key, &client).await;
        assert_eq!(first["provenance"]["cache"]["hit"], false);
        assert_eq!(second["provenance"]["cache"]["hit"], true);
        assert!(second["provenance"]["cache"]["storedAt"].is_string());
        assert_eq!(
            second["provenance"]["observedAt"],
            first["provenance"]["observedAt"]
        );
        assert_eq!(second["value"]["description"], "A login form.");
        assert_eq!(second["value"]["structured"]["status"], "absent");
        assert_eq!(second["value"], first["value"]);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the model ran once");
    }

    /// raw > 0, kept == 0, belowConfidence == 0 (every block was whitespace):
    /// the model looked at its blocks in full and found no text — `absent`
    /// over coverage `{considered: raw, measured: raw}`.
    #[tokio::test]
    async fn extract_whitespace_only_blocks_is_absent_over_the_raw_blocks() {
        let blank = stub_model(
            r#"[{"bbox":{"x":0,"y":0,"w":10,"h":10},"text":"   ","confidence":0.9},
                {"bbox":{"x":0,"y":20,"w":10,"h":10},"text":"\n","confidence":0.1}]"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let v = envelope_wire(&extract_against(&blank, 0.5).await);
        assert_eq!(v["status"], "absent", "{v}");
        assert_eq!(
            v["provenance"]["coverage"],
            serde_json::json!({"considered": 2, "measured": 2, "unmeasured": []})
        );
    }

    /// An invalid twin degrades the caption: the outer coverage names
    /// `structured` as the unmeasured dimension, and the sum holds.
    #[tokio::test]
    async fn describe_invalid_twin_outer_coverage_names_structured_unmeasured() {
        let invalid = stub_model(
            r#"{"description":"d","structured":{"layout":"sidebar","confidence":0.8}}"#,
            Arc::new(AtomicUsize::new(0)),
        )
        .await;
        let v = envelope_wire(
            &run_describe(
                &VlmClient::new(invalid, "vlm"),
                Ok(image(sample_time())),
                None,
                256,
            )
            .await,
        );
        assert_eq!(v["status"], "measured");
        assert_eq!(
            v["provenance"]["coverage"],
            serde_json::json!({
                "considered": 1,
                "measured": 0,
                "unmeasured": [{"dimension": "structured", "count": 1, "code": "model_reply_unparseable"}]
            })
        );
        assert!(
            v["provenance"]["confidence"].is_null(),
            "an invalid twin's self-reported number is not stamped"
        );
    }
    /// A VLM reply that is bare JSON `null` / boolean / number / array is no
    /// caption: describe answers `unknown{model_reply_unparseable}` — never a
    /// measured caption reading its literal text — and it is not cached.
    #[tokio::test]
    async fn a_non_object_non_string_json_reply_is_unparseable_and_not_cached() {
        for reply in ["null", "true", "42", "[1, 2]"] {
            let hits = Arc::new(AtomicUsize::new(0));
            let endpoint = stub_model(reply, hits.clone()).await;
            let dir = tempfile::tempdir().expect("tempdir");
            let cache =
                qontinui_vision_core::VisionCache::new(dir.path(), 8 * 1024 * 1024).expect("cache");
            let key = qontinui_vision_core::sha256_of(reply.as_bytes());
            let client = VlmClient::new(endpoint, "vlm");

            let first = describe_cached(&cache, &key, &client).await;
            assert_eq!(first["status"], "unknown", "{reply}: {first}");
            assert_eq!(
                first["unknown"]["code"], "model_reply_unparseable",
                "{reply}"
            );
            assert!(first.get("value").is_none(), "{reply}: {first}");
            assert_eq!(cache.stats().entries, 0, "{reply}: nothing stored");
            let second = describe_cached(&cache, &key, &client).await;
            assert_eq!(second["provenance"]["cache"]["hit"], false, "{reply}");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                2,
                "{reply}: the model ran again"
            );
        }
    }
}
