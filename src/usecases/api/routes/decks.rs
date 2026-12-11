//! Deck CRUD and property routes.
//!
//! Deck UUIDs are globally unique, so routes that name an existing deck are flat
//! (`/api/decks/{deck_uuid}`). The owning channel stays in the path only for
//! creation (no deck UUID exists yet) and for reorder (the ordinals are scoped
//! to one channel).

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use utoipa::ToSchema;

use crate::channel::DeckRenderFps;
use crate::engine::EngineCommand;
use crate::usecases::api::{command_response, SharedState};

/// Strip `..` components from a path to prevent directory traversal attacks.
/// If the path can be canonicalized (i.e. it exists), use the canonical form;
/// otherwise strip `..` components manually and return the cleaned path.
fn sanitize_path(p: &std::path::Path) -> std::path::PathBuf {
    if let Ok(canonical) = p.canonicalize() {
        return canonical;
    }
    // File doesn't exist yet or can't be resolved — strip traversal components
    p.components()
        .filter(|c| !matches!(c, std::path::Component::ParentDir))
        .collect()
}

#[cfg(test)]
mod sanitize_path_tests {
    use super::sanitize_path;
    use std::path::{Component, Path, PathBuf};

    /// A path guaranteed not to exist on disk, so `canonicalize` fails and the
    /// deterministic `..`-stripping branch runs (no filesystem dependency).
    fn nonexistent(p: &str) -> PathBuf {
        let path = PathBuf::from(p);
        assert!(
            path.canonicalize().is_err(),
            "test path unexpectedly exists"
        );
        path
    }

    fn has_parent_dir(p: &Path) -> bool {
        p.components().any(|c| matches!(c, Component::ParentDir))
    }

    #[test]
    fn strips_all_parent_dir_components() {
        let cleaned = sanitize_path(&nonexistent(
            "/varda_test_nope/foo/../bar/../../baz_zzz_missing",
        ));
        assert!(!has_parent_dir(&cleaned), "'..' survived: {cleaned:?}");
    }

    #[test]
    fn retains_non_traversal_components() {
        let cleaned = sanitize_path(&nonexistent("../../secret_zzz_missing_dir/asset.png"));
        assert!(!has_parent_dir(&cleaned));
        // The real, non-traversal segments must be preserved.
        let s = cleaned.to_string_lossy();
        assert!(s.contains("secret_zzz_missing_dir"), "lost segment: {s}");
        assert!(s.contains("asset.png"), "lost filename: {s}");
    }

    #[test]
    fn normal_relative_path_passes_through_unchanged() {
        let cleaned = sanitize_path(&nonexistent("assets_zzz_missing/textures/tile.png"));
        assert_eq!(
            cleaned,
            PathBuf::from("assets_zzz_missing/textures/tile.png")
        );
    }

    #[test]
    fn bare_parent_dir_reduces_to_empty() {
        let cleaned = sanitize_path(&nonexistent("nope_zzz/.."));
        // ".." is stripped; only the leading normal component remains.
        assert!(!has_parent_dir(&cleaned));
        assert_eq!(cleaned, PathBuf::from("nope_zzz"));
    }
}

#[derive(Deserialize, ToSchema)]
pub struct AddShaderDeckBody {
    /// Name of the shader to load into the new deck.
    pub shader_name: String,
}

#[derive(Deserialize, ToSchema)]
pub struct DeckOpacityBody {
    /// Opacity value from 0.0 (transparent) to 1.0 (opaque).
    pub opacity: f32,
}

#[derive(Deserialize, ToSchema)]
pub struct DeckBlendModeBody {
    /// Blend mode for compositing this deck.
    pub mode: crate::engine::BlendMode,
}

#[derive(Deserialize, ToSchema)]
pub struct DeckBoolBody {
    /// Boolean toggle value.
    pub value: bool,
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/shader", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddShaderDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_shader_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddShaderDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::AddDeck {
            channel_uuid,
            shader_name: body.shader_name,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(delete, path = "/api/decks/{deck_uuid}", params(("deck_uuid" = String, Path, description = "Deck UUID")), responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn remove_deck(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::RemoveDeck { deck_uuid })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// A layer's own mask, or `null` to take it away.
#[derive(Deserialize, ToSchema)]
pub struct LayerMaskBody {
    pub mask: Option<crate::engine::value::mask::EffectMask>,
}

/// Set or clear a layer's own mask: a shape cut out of it, or kept alone.
///
/// Transparent inside the shape, so what is under the layer shows through;
/// inverted, only the shape is kept. Positions are UV of the frame as it is
/// seen now; the mask is taken as drawn on the layer as it is placed at
/// this moment, and moves, scales, turns and mirrors with the layer from
/// then on (`"placed"` in the mask says how the layer was placed when it
/// was drawn, as the state gives it back). Answers with the UUID of the
/// effect carrying it (empty once taken away).
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/mask", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = LayerMaskBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 400, description = "The mask has no area"), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_layer_mask(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<LayerMaskBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetLayerMask {
            deck_uuid,
            mask: body.mask,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/opacity", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckOpacityBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_opacity(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckOpacityBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckOpacity {
            deck_uuid,
            opacity: body.opacity,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/blend-mode", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckBlendModeBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_blend_mode(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckBlendModeBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckBlendMode {
            deck_uuid,
            mode: body.mode,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/solo", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckBoolBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_solo(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckBoolBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckSolo {
            deck_uuid,
            solo: body.value,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/mute", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckBoolBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_mute(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckBoolBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckMute {
            deck_uuid,
            mute: body.value,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct AddImageDeckBody {
    /// File path to the image asset.
    #[schema(value_type = String)]
    pub path: std::path::PathBuf,
}

#[derive(Deserialize, ToSchema)]
pub struct AddVideoDeckBody {
    /// File path to the video asset.
    #[schema(value_type = String)]
    pub path: std::path::PathBuf,
}

#[derive(Deserialize, ToSchema)]
pub struct AddSolidColorDeckBody {
    /// RGBA colour as four floats in 0.0–1.0.
    pub color: [f32; 4],
}

#[derive(Deserialize, ToSchema)]
pub struct AddCameraDeckBody {
    /// Numeric identifier of the camera device.
    pub camera_id: u32,
    /// The size and rate to open it at (`GET /api/state/cameras` lists them);
    /// its best when left out.
    #[serde(default)]
    pub mode: Option<crate::engine::value::camera::CameraMode>,
}

#[derive(Deserialize, ToSchema)]
pub struct AddDepthSensorDeckBody {
    /// Numeric identifier of the depth sensor device.
    pub depth_sensor_id: u32,
}

/// Capture target in handle-free form. Either `{"kind":"display","name":"..."}`
/// or `{"kind":"window","app":"...","title":"..."}` — matched against the last
/// enumeration, so call `POST /api/devices/screen/scan` first if unsure. A
/// display's `uuid`, as the scan lists it, picks that screen whatever number
/// it is listed under.
#[derive(Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenCaptureTargetBody {
    Display {
        name: String,
        #[serde(default)]
        uuid: Option<String>,
    },
    Window {
        app: String,
        #[serde(default)]
        title: String,
    },
}

impl From<ScreenCaptureTargetBody> for crate::scene::CaptureTargetConfig {
    fn from(b: ScreenCaptureTargetBody) -> Self {
        match b {
            ScreenCaptureTargetBody::Display { name, uuid } => Self::Display { name, uuid },
            ScreenCaptureTargetBody::Window { app, title } => Self::Window { app, title },
        }
    }
}

#[derive(Deserialize, ToSchema)]
pub struct ScreenCaptureCropBody {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// A screen or window another layer captures already is shared with it as
/// it runs: the rate, crop and cursor asked here are those of a capture
/// opened new.
#[derive(Deserialize, ToSchema)]
pub struct AddScreenCaptureDeckBody {
    pub target: ScreenCaptureTargetBody,
    /// Capture frames per second, 1–120. Defaults to 30.
    #[serde(default)]
    pub rate: Option<f32>,
    /// Normalized crop within the target. Omit for the full frame.
    #[serde(default)]
    pub crop: Option<ScreenCaptureCropBody>,
    #[serde(default)]
    pub show_cursor: Option<bool>,
    /// Exclude Nida's own windows. Defaults to `true` for displays (so a
    /// full-display capture is not an infinite mirror) and `false` for windows.
    #[serde(default)]
    pub exclude_varda: Option<bool>,
}

/// Which Varda-internal output a tap deck reads. See spec/program-tap.md.
#[derive(Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TapSourceBody {
    MasterProgram,
    Channel { uuid: String },
    /// A bus's program as it is shown — a fade in flight and what is drawn
    /// over the bus included — at the bus's own region size, a frame late.
    Bus { uuid: String },
}

impl From<TapSourceBody> for crate::scene::TapSourceConfig {
    fn from(b: TapSourceBody) -> Self {
        match b {
            TapSourceBody::MasterProgram => Self::MasterProgram,
            TapSourceBody::Channel { uuid } => Self::of_a_channel_as_written(uuid),
            TapSourceBody::Bus { uuid } => Self::Bus { uuid },
        }
    }
}

#[derive(Deserialize, ToSchema)]
pub struct TapSourceRequestBody {
    pub source: TapSourceBody,
}

#[derive(Deserialize, ToSchema)]
pub struct ScreenCaptureTargetRequestBody {
    pub target: ScreenCaptureTargetBody,
}

#[derive(Deserialize, ToSchema)]
pub struct MoveDeckBody {
    /// UUID of the channel to move the deck into (its own channel reorders).
    pub dst_channel_uuid: String,
    /// Put it just before this deck in that channel; omit for the end.
    #[serde(default)]
    pub before_deck_uuid: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct ReorderDeckBody {
    /// Current position of the deck within its channel.
    pub from_idx: usize,
    /// Target position of the deck within its channel.
    pub to_idx: usize,
}

#[derive(Deserialize, ToSchema)]
pub struct DeckScalingModeBody {
    /// How the deck content is scaled to fit the output.
    pub mode: crate::internal::deck::ScalingMode,
}

#[derive(Deserialize, ToSchema)]
pub struct SetTransitionBody {
    /// Shader name for the transition, or null to clear.
    pub shader_name: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct SetParamBody {
    /// Slash-separated path identifying the parameter, e.g.
    /// `deck/<deck_uuid>/effect/<effect_uuid>/param/<name>`.
    pub path: String,
    /// New value: a plain number, `true`/`false`, four numbers for a colour
    /// (RGBA) or two for a point. A number is a control position, as MIDI
    /// and OSC send it, not the value itself — for a generator or effect
    /// parameter 0 is its min and 1 its max, an integer one's choices split
    /// evenly between; other paths scale it their own way.
    pub value: crate::internal::params::ParamValue,
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/image", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddImageDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_image_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddImageDeckBody>,
) -> impl IntoResponse {
    let path = sanitize_path(&body.path);
    match state
        .send_command(EngineCommand::AddImageDeck { channel_uuid, path })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/video", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddVideoDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_video_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddVideoDeckBody>,
) -> impl IntoResponse {
    let path = sanitize_path(&body.path);
    match state
        .send_command(EngineCommand::AddVideoDeck { channel_uuid, path })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/solid", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddSolidColorDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_solid_color_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddSolidColorDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::AddSolidColorDeck {
            channel_uuid,
            color: body.color,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/camera", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddCameraDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_camera_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddCameraDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::AddCameraDeck {
            channel_uuid,
            camera_id: body.camera_id,
            mode: body.mode,
            audio: None,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/depth", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddDepthSensorDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Depth Sensors")]
pub async fn add_depth_sensor_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddDepthSensorDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::AddDepthSensorDeck {
            channel_uuid,
            depth_sensor_id: body.depth_sensor_id,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/screen", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = AddScreenCaptureDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel or capture target not found")), tag = "Screen Capture")]
pub async fn add_screen_capture_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<AddScreenCaptureDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::AddScreenCaptureDeck {
            channel_uuid,
            target: body.target.into(),
            rate: body.rate,
            crop: body.crop.map(|c| crate::scene::CaptureCropConfig {
                x: c.x,
                y: c.y,
                w: c.w,
                h: c.h,
            }),
            show_cursor: body.show_cursor,
            exclude_varda: body.exclude_varda,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/tap", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = TapSourceRequestBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_tap_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<TapSourceRequestBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::AddTapDeck {
            channel_uuid,
            source: body.source.into(),
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/tap/source", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = TapSourceRequestBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found or is not a tap")), tag = "Decks")]
pub async fn set_tap_source(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<TapSourceRequestBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetTapSource {
            deck_uuid,
            source: body.source.into(),
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// Point a screen capture layer at another screen or window, or at its own
/// picked again; its rate, crop and cursor are kept — or, of a screen or
/// window another layer captures already, taken from that capture, which
/// the layers of one screen or window share. A display is kept by
/// its own identity from then on — one a show saved by its name alone
/// (before 0.9.9) goes by that name, whichever screen has it, until picked.
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/screen/target", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = ScreenCaptureTargetRequestBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 400, description = "Not a screen capture layer, or no capture target matches"), (status = 404, description = "Deck not found")), tag = "Screen Capture")]
pub async fn set_screen_capture_target(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<ScreenCaptureTargetRequestBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetScreenCaptureTarget {
            deck_uuid,
            target: body.target.into(),
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(post, path = "/api/decks/{deck_uuid}/move", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = MoveDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck or destination channel not found")), tag = "Decks")]
pub async fn move_deck(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<MoveDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::MoveDeck {
            deck_uuid,
            dst_channel_uuid: body.dst_channel_uuid,
            before_deck_uuid: body.before_deck_uuid,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/channels/{channel_uuid}/decks/reorder", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = ReorderDeckBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn reorder_deck(
    State(state): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(body): Json<ReorderDeckBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::ReorderDeck {
            channel_uuid,
            from_idx: body.from_idx,
            to_idx: body.to_idx,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct DeckRenderFpsBody {
    pub render_fps: DeckRenderFps,
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/render-fps", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckRenderFpsBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_render_fps(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckRenderFpsBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckRenderFps {
            deck_uuid,
            render_fps: body.render_fps,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct DeckRenderScaleBody {
    /// `Full`, `Half` (half width and height, a quarter of the pixels) or
    /// `Quarter` of the master resolution.
    pub scale: crate::engine::types::DeckRenderScale,
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/render-scale", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckRenderScaleBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_render_scale(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckRenderScaleBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckRenderScale {
            deck_uuid,
            scale: body.scale,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/transparent", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckBoolBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_transparent(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckBoolBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckTransparent {
            deck_uuid,
            transparent: body.value,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// A colour, straight RGBA 0 to 1.
#[derive(serde::Deserialize, utoipa::ToSchema)]
pub struct DeckColorBody {
    pub color: [f32; 4],
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/color", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckColorBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_color(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckColorBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckColor {
            deck_uuid,
            color: body.color,
        })
        .await
    {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/decks/{deck_uuid}/scaling-mode", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DeckScalingModeBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_scaling_mode(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<DeckScalingModeBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetDeckScalingMode {
            deck_uuid,
            mode: body.mode,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[utoipa::path(put, path = "/api/mixer/transition", request_body = SetTransitionBody, responses((status = 200, body = crate::usecases::api::ApiReply)), tag = "Mixer")]
pub async fn set_transition(
    State(state): State<SharedState>,
    Json(body): Json<SetTransitionBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetTransition {
            shader_name: body.shader_name,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// Set a parameter by path as MIDI and OSC do: a number is a control position.
///
/// Not the value itself. For a generator or effect parameter, 0 is its min
/// and 1 its max (0 and 1 where it declares none), and an integer one's
/// choices are split evenly between; `/api/state` shows the values
/// themselves, with their limits. Other paths scale the number their own way
/// — speed, a time in the clip, frames per second, a mode chosen by range.
/// To write a generator or effect parameter's value as `/api/state` shows
/// it, send `SetEffectParam` or `SetGeneratorParam` to `POST /api/command`;
/// a whole number for an integer parameter is kept an integer.
#[utoipa::path(put, path = "/api/params", request_body = SetParamBody, responses((status = 200, body = crate::usecases::api::ApiReply)), tag = "Params")]
pub async fn set_param(
    State(state): State<SharedState>,
    Json(body): Json<SetParamBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::SetParam {
            path: body.path,
            value: body.value,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// Applies any `EngineCommand` sent as JSON, and answers as every route does
/// (see `ApiReply`).
///
/// The body is an externally-tagged `EngineCommand`, documented as unconstrained
/// JSON: the enum has no `ToSchema` derive, and a hand-written approximation of
/// several hundred variants would drift from the real vocabulary. Use the typed
/// routes for a documented body.
#[utoipa::path(post, path = "/api/command",
    request_body = serde_json::Value,
    responses((status = 200, body = crate::usecases::api::ApiReply)),
    tag = "System")]
pub async fn generic_command(
    State(state): State<SharedState>,
    Json(cmd): Json<EngineCommand>,
) -> impl IntoResponse {
    match state.send_command(cmd).await {
        Ok(result) => command_response(result),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

// ── Video Playback ─────────────────────────────────────────────────

#[utoipa::path(post, path = "/api/decks/{deck_uuid}/video/toggle-play", params(("deck_uuid" = String, Path, description = "Deck UUID")), responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_toggle_play(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoTogglePlay { deck_uuid })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct VideoSeekBody {
    /// Seek position in seconds from the start of the video.
    pub position_secs: f64,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/video/seek", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = VideoSeekBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_seek(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<VideoSeekBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSeek {
            deck_uuid,
            position_secs: b.position_secs,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct VideoSpeedBody {
    /// Playback speed multiplier (1.0 = normal speed).
    pub speed: f64,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/video/speed", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = VideoSpeedBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_set_speed(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<VideoSpeedBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSetSpeed {
            deck_uuid,
            speed: b.speed,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct VideoLoopModeBody {
    /// Loop behaviour for the video.
    pub mode: crate::video::LoopMode,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/video/loop-mode", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = VideoLoopModeBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_set_loop_mode(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<VideoLoopModeBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSetLoopMode {
            deck_uuid,
            mode: b.mode,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct VideoPointBody {
    /// Time position in seconds.
    pub secs: f64,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/video/in-point", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = VideoPointBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_set_in_point(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<VideoPointBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSetInPoint {
            deck_uuid,
            secs: b.secs,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/video/out-point", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = VideoPointBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_set_out_point(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<VideoPointBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSetOutPoint {
            deck_uuid,
            secs: b.secs,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}
#[utoipa::path(delete, path = "/api/decks/{deck_uuid}/video/in-out-points", params(("deck_uuid" = String, Path, description = "Deck UUID")), responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Video")]
pub async fn video_clear_in_out(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoClearInOutPoints { deck_uuid })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct VideoTransportSyncBody {
    pub mode: crate::video::TransportSyncMode,
    #[serde(default)]
    pub offset: f64,
    #[serde(default)]
    pub delay_frames: i32,
}
#[utoipa::path(
    put,
    path = "/api/decks/{deck_uuid}/video/transport-sync",
    params(("deck_uuid" = String, Path, description = "Deck UUID")),
    request_body = VideoTransportSyncBody,
    responses(
        (status = 200, body = crate::usecases::api::ApiReply),
        (status = 400, description = "Not a video deck"),
        (status = 404, description = "Deck not found")
    ),
    tag = "Video"
)]
pub async fn video_set_transport_sync(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<VideoTransportSyncBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSetTransportSync {
            deck_uuid,
            sync: crate::video::DeckTransportSync {
                mode: b.mode,
                offset: b.offset,
                delay_frames: b.delay_frames,
            },
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[utoipa::path(
    put,
    path = "/api/decks/{deck_uuid}/video/auto",
    params(("deck_uuid" = String, Path, description = "Deck UUID")),
    request_body = crate::engine::value::video::AutoPlayback,
    responses(
        (status = 200, body = crate::usecases::api::ApiReply),
        (status = 400, description = "Not a clip"),
        (status = 404, description = "Deck not found")
    ),
    tag = "Video"
)]
/// What a clip does by itself going on and off air: Auto Play, Auto Pause,
/// Auto Restart (on air is on Main or on any bus's Program).
pub async fn video_set_auto_playback(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(auto): Json<crate::engine::value::video::AutoPlayback>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::VideoSetAutoPlayback { deck_uuid, auto })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

// ── Auto-Transitions ───────────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct AutoTransBoolBody {
    /// Boolean toggle value.
    pub value: bool,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/auto-transition/enabled", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = AutoTransBoolBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Auto Transitions")]
pub async fn set_auto_transition_enabled(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<AutoTransBoolBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::SetAutoTransitionEnabled {
            deck_uuid,
            enabled: b.value,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/auto-transition/trigger", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = AutoTransBoolBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Auto Transitions")]
pub async fn set_auto_transition_trigger(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<AutoTransBoolBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::SetAutoTransitionTrigger {
            deck_uuid,
            clip_end: b.value,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct DurationBody {
    /// Numeric duration value.
    pub value: f64,
    /// Unit of the duration (seconds or beats).
    pub unit: crate::channel::DurationUnit,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/auto-transition/play-duration", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DurationBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Auto Transitions")]
pub async fn set_auto_transition_play_duration(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<DurationBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::SetAutoTransitionPlayDuration {
            deck_uuid,
            value: b.value,
            unit: b.unit,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/auto-transition/duration", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = DurationBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Auto Transitions")]
pub async fn set_auto_transition_duration(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<DurationBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::SetAutoTransitionDuration {
            deck_uuid,
            value: b.value,
            unit: b.unit,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct ShaderNameBody {
    /// Shader name, or null to clear.
    pub shader_name: Option<String>,
}
#[utoipa::path(put, path = "/api/decks/{deck_uuid}/auto-transition/shader", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = ShaderNameBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Auto Transitions")]
pub async fn set_auto_transition_shader(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(b): Json<ShaderNameBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::SetAutoTransitionShader {
            deck_uuid,
            shader_name: b.shader_name,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

// ── External I/O Sources ───────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct NdiSourceBody {
    /// Name of the NDI source to receive.
    pub source_name: String,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/ndi", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = NdiSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_ndi_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<NdiSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddNdiDeck {
            channel_uuid,
            source_name: b.source_name,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct SyphonSourceBody {
    /// Name of the Syphon server to receive.
    pub server_name: String,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/syphon", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = SyphonSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_syphon_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<SyphonSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddSyphonDeck {
            channel_uuid,
            server_name: b.server_name,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct SrtSourceBody {
    /// SRT stream URL.
    pub url: String,
    /// SRT connection mode (caller or listener).
    pub mode: crate::stream::SrtMode,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/srt", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = SrtSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_srt_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<SrtSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddSrtDeck {
            channel_uuid,
            url: b.url,
            mode: b.mode,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct HlsSourceBody {
    /// HLS stream URL (.m3u8).
    pub url: String,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/hls", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = HlsSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_hls_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<HlsSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddHlsDeck {
            channel_uuid,
            url: b.url,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct DashSourceBody {
    /// DASH stream URL (.mpd).
    pub url: String,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/dash", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = DashSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_dash_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<DashSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddDashDeck {
            channel_uuid,
            url: b.url,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct RtmpSourceBody {
    /// RTMP stream URL.
    pub url: String,
    /// Connection mode (Pull or Listen).
    pub mode: crate::stream::RtmpMode,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/rtmp", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = RtmpSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_rtmp_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<RtmpSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddRtmpDeck {
            channel_uuid,
            url: b.url,
            mode: b.mode,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct HtmlSourceBody {
    /// HTML content URL or local file path.
    pub url: String,
}
#[utoipa::path(post, path = "/api/channels/{channel_uuid}/decks/html", params(("channel_uuid" = String, Path, description = "Channel UUID")), request_body = HtmlSourceBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Channel not found")), tag = "Decks")]
pub async fn add_html_deck(
    State(s): State<SharedState>,
    Path(channel_uuid): Path<String>,
    Json(b): Json<HtmlSourceBody>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::AddHtmlDeck {
            channel_uuid,
            url: b.url,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[utoipa::path(post, path = "/api/decks/{deck_uuid}/html/reload", params(("deck_uuid" = String, Path, description = "Deck UUID")), responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn reload_html_deck(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::ReloadHtmlDeck { deck_uuid })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

/// Body for opening/closing the interactive window of an HTML deck.
#[derive(Deserialize, ToSchema)]
pub struct HtmlInteractiveBody {
    /// True to open the interactive window, false to close it.
    pub open: bool,
}

#[utoipa::path(post, path = "/api/decks/{deck_uuid}/html/interactive", params(("deck_uuid" = String, Path, description = "Deck UUID")), request_body = HtmlInteractiveBody, responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Decks")]
pub async fn set_html_interactive(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<HtmlInteractiveBody>,
) -> impl IntoResponse {
    let cmd = if body.open {
        EngineCommand::OpenHtmlInteractive { deck_uuid }
    } else {
        EngineCommand::CloseHtmlInteractive
    };
    match s.send_command(cmd).await {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

// ── Generator parameters ──────────────────────────────────────────

/// Put a layer's own generator parameters back to their defaults.
///
/// Only a generated layer's (a shader source's) own; its effects — Transform,
/// Crop and the rest — are left as they are. Reset an effect with
/// `ResetEffectParams` to `POST /api/command`.
#[utoipa::path(post, path = "/api/decks/{deck_uuid}/params/reset", params(("deck_uuid" = String, Path, description = "Deck UUID")), responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")), tag = "Params")]
pub async fn reset_generator_params(
    State(s): State<SharedState>,
    Path(deck_uuid): Path<String>,
) -> impl IntoResponse {
    match s
        .send_command(EngineCommand::ResetGeneratorParamsToDefaults { deck_uuid })
        .await
    {
        Ok(r) => command_response(r),
        Err(m) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, m).into_response(),
    }
}

#[derive(Deserialize, ToSchema)]
pub struct RequestAnalyzerBody {
    /// Analyzer type to request (e.g. "`face_detect`", "brightness").
    pub analyzer_type: String,
    /// Options passed to the analyzer (optional, default empty object).
    #[serde(default)]
    pub options: serde_json::Value,
}

/// Attach an analyzer to a deck (reference-counted). Body: `{"analyzer_type", "options"}`.
#[utoipa::path(post, path = "/api/decks/{deck_uuid}/analyzers",
    params(("deck_uuid" = String, Path, description = "Deck UUID")),
    request_body = RequestAnalyzerBody,
    responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")),
    tag = "Analyzers")]
pub async fn request_analyzer(
    State(state): State<SharedState>,
    Path(deck_uuid): Path<String>,
    Json(body): Json<RequestAnalyzerBody>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::RequestAnalyzer {
            deck_id: deck_uuid,
            analyzer_type: body.analyzer_type,
            options: body.options,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// Release an analyzer; it stops when the last consumer detaches.
#[utoipa::path(delete, path = "/api/decks/{deck_uuid}/analyzers/{analyzer_type}",
    params(
        ("deck_uuid" = String, Path, description = "Deck UUID"),
        ("analyzer_type" = String, Path, description = "Analyzer type to release"),
    ),
    responses((status = 200, body = crate::usecases::api::ApiReply), (status = 404, description = "Deck not found")),
    tag = "Analyzers")]
pub async fn release_analyzer(
    State(state): State<SharedState>,
    Path((deck_uuid, analyzer_type)): Path<(String, String)>,
) -> impl IntoResponse {
    match state
        .send_command(EngineCommand::ReleaseAnalyzer {
            deck_id: deck_uuid,
            analyzer_type,
        })
        .await
    {
        Ok(r) => command_response(r),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

#[cfg(test)]
mod tap_source_tests {
    use super::TapSourceRequestBody;
    use crate::scene::TapSourceConfig;

    /// What the API takes for a layer's tap source, each kind as it is
    /// sent: the master, a channel, a bus — and a bus as a show's file has
    /// it (a channel's UUID that says `bus:`), which no channel is.
    #[test]
    fn a_tap_source_is_taken_as_the_api_names_it() {
        let taken = |json: &str| -> TapSourceConfig {
            let body: TapSourceRequestBody = serde_json::from_str(json).expect("a tap source");
            body.source.into()
        };
        assert_eq!(
            taken(r#"{"source": {"kind": "master_program"}}"#),
            TapSourceConfig::MasterProgram
        );
        assert_eq!(
            taken(r#"{"source": {"kind": "channel", "uuid": "c1"}}"#),
            TapSourceConfig::Channel { uuid: "c1".into() }
        );
        assert_eq!(
            taken(r#"{"source": {"kind": "bus", "uuid": "b1"}}"#),
            TapSourceConfig::Bus { uuid: "b1".into() }
        );
        assert_eq!(
            taken(r#"{"source": {"kind": "channel", "uuid": "bus:b1"}}"#),
            TapSourceConfig::Bus { uuid: "b1".into() }
        );
        assert!(serde_json::from_str::<TapSourceRequestBody>(r#"{"source": {"kind": "bus"}}"#).is_err());
    }
}
