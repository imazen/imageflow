use super::{parse_json, parse_json_with_limit};
use crate::internal_prelude::works_everywhere::*;
use crate::json::*;
use crate::parsing::GraphTranslator;
use crate::parsing::IoTranslator;
use crate::Context;
use imageflow_types::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::error;
use std::fs::File;
use std::fs::{self, ReadDir};
use std::io::Write;
use std::io::{self, Read};
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use zenhash::Xxh3;

#[cfg(feature = "json-schema")]
use schemars::{schema_for, JsonSchema};

#[cfg(feature = "schema-export")]
use utoipa::{Modify, OpenApi, ToSchema};

pub fn invoke(context: &mut Context, method: &str, json: &[u8]) -> Result<JsonResponse> {
    let max_json = context.current_security().max_json_bytes;
    if let Some(max) = max_json
        && json.len() > max
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "JSON payload is {} bytes, exceeding maximum of {} bytes",
            json.len(),
            max
        ));
    }
    if let Some(response) = try_invoke_static(method, json)? {
        return Ok(response);
    }
    match method {
        "v1/build" | "v0.1/build" => {
            let input = parse_json_with_limit::<s::Build001>(json, max_json)?;
            let output = build(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/get_image_info" | "v0.1/get_image_info" => {
            let input = parse_json_with_limit::<s::GetImageInfo001>(json, max_json)?;
            let output = get_image_info(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/get_scaled_image_info" => {
            let input = parse_json_with_limit::<s::GetImageInfo001>(json, max_json)?;
            let output = get_scaled_image_info(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/estimate" => {
            let input = parse_json_with_limit::<s::EstimateEncode001>(json, max_json)?;
            let output = estimate(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/tell_decoder" | "v0.1/tell_decoder" => {
            let input = parse_json_with_limit::<s::TellDecoder001>(json, max_json)?;
            let output = tell_decoder(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/schema/formats/v1/decodable" => {
            let _input = parse_json_with_limit::<s::EmptyRequest>(json, max_json)?;
            let output = list_decodable_formats(context)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/context/restrict_security" => {
            let input =
                parse_json_with_limit::<s::json_messages::RestrictSecurity001>(json, max_json)?;
            let output = restrict_security(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/context/capabilities" => {
            let _input = parse_json_with_limit::<s::EmptyRequest>(json, max_json)?;
            let output = get_context_capabilities(context)?;
            Ok(JsonResponse::ok(output))
        }
        "v1/execute" | "v0.1/execute" => {
            let input = parse_json_with_limit::<s::Execute001>(json, max_json)?;
            let output = execute(context, input)?;
            Ok(JsonResponse::ok(output))
        }
        _ => Err(nerror!(ErrorKind::InvalidMessageEndpoint)),
    }
}

pub fn try_invoke_static(method: &str, json: &[u8]) -> Result<Option<JsonResponse>> {
    match method {
        "v1/schema/riapi/latest/get" => {
            let input = parse_json::<s::EmptyRequest>(json)?;
            let output = get_riapi_schema()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/schema/riapi/latest/list_keys" => {
            let input = parse_json::<s::EmptyRequest>(json)?;
            let output = list_riapi_keys()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/schema/riapi/v1/keys" => {
            let _input = parse_json::<s::EmptyRequest>(json)?;
            let output = list_riapi_keys_by_backend()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/schema/riapi/latest/validate" => {
            let input = parse_json::<s::ValidateQueryString>(json)?;
            let output = validate_riapi_query_string(input)?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/schema/openapi/latest/get" => {
            let output = get_openapi_schema_json()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/get_version_info" => {
            let input = parse_json::<s::EmptyRequest>(json)?;
            let output = get_version_info()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/capabilities" => {
            let _input = parse_json::<s::EmptyRequest>(json)?;
            let output = get_capabilities()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/schema/list-schema-endpoints" => {
            let input = parse_json::<s::EmptyRequest>(json)?;
            let output = list_schema_endpoints()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        #[cfg(feature = "json-schema")]
        "v1/schema/json/latest/v1/all" => {
            let input = parse_json::<s::EmptyRequest>(json)?;
            let output = get_json_schemas_v1()?;
            Ok(Some(JsonResponse::ok(output)))
        }
        "v1/brew_coffee" => Ok(Some(JsonResponse::teapot())),
        _ => Ok(None),
    }
}

// Define a struct to implement the Modify trait for customizing schema names
#[cfg(feature = "schema-export")]
struct SchemaNamer;

#[cfg(feature = "schema-export")]
impl Modify for SchemaNamer {
    fn modify(&self, schema: &mut utoipa::openapi::OpenApi) {
        // Attempt to remove the module path prefix like `imageflow_type` or `json_message`
        let mut title = schema.info.title.to_owned();
        // truncate the start of the string,
        if let Some(last_part) = title.rsplit("::").next() {
            title = last_part.to_string();
        }
        schema.info.title = title;
    }
}

// Generic wrapper for successful JSON responses (matches Response001 structure)
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonAnswer<T> {
    #[cfg_attr(feature = "schema-export", schema(example = 200))]
    pub code: i64,
    #[cfg_attr(feature = "schema-export", schema(example = true))]
    pub success: bool,
    pub message: Option<String>,
    pub data: T, // Specific payload for the endpoint
}

/// Literal `"none"` payload emitted on ordinary `v1` error responses (matches
/// `ResponsePayload::None` serialized by `Response001`).
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorDataNone {
    None,
}

// Specific wrapper for error JSON responses (matches Response001 structure)
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonError {
    #[cfg_attr(feature = "schema-export", schema(example = 500))]
    pub code: i64,
    #[cfg_attr(feature = "schema-export", schema(example = false))]
    pub success: bool,
    #[cfg_attr(feature = "schema-export", schema(example = "Detailed error message"))]
    pub message: Option<String>,
    /// Ordinary `v1` errors serialize the string literal `"none"` (matching `ResponsePayload::None`).
    pub data: ErrorDataNone,
    /// Optional structured error details (`category_code`, machine-readable `reason`, format/codec/direction, limits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_details: Option<json_messages::ErrorDetails>,
}

// --- Specific Success Response Structs ---

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildV1Response {
    pub job_result: JobResult,
}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetImageInfoV1Response {
    pub image_info: ImageInfo,
}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetScaledImageInfoV1Response {
    pub image_info: ImageInfo,
}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TellDecoderV1Response {}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecuteV1Response {
    pub job_result: JobResult,
}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetVersionInfoV1Response {
    pub version_info: VersionInfo,
}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetRiapiSchemaV1Response {
    pub schema: json_messages::QueryStringSchema,
}

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListRiapiKeysV1Response {
    pub schema: json_messages::QueryStringSchema,
} // Reuse schema type

#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidateRiapiQueryStringV1Response {
    pub results: json_messages::QueryStringValidationResults,
}

/// Response of `v1/schema/riapi/v1/keys`: the understood RIAPI keys, per backend,
/// each tagged with a version identifier (issue #699).
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListRiapiKeysByBackendV1Response {
    pub backends: Vec<json_messages::RiapiKeysBackend>,
}

/// Response of `v1/schema/formats/v1/decodable`: the formats this context can
/// decode, reflecting the runtime `EnabledCodecs` state (issue #700).
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListDecodableFormatsV1Response {
    pub formats: Vec<json_messages::DecodableFormat>,
}

// New response structs for JSON schema endpoints
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListSchemaEndpointsResponse {
    pub endpoints: Vec<String>,
}

#[cfg(feature = "json-schema")]
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointSchemaPair {
    #[cfg_attr(feature = "schema-export", schema(value_type = Object))]
    pub input_schema: schemars::Schema,
    #[cfg_attr(feature = "schema-export", schema(value_type = Object))]
    pub output_schema: schemars::Schema,
}

#[cfg(feature = "json-schema")]
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllJsonSchemasV1 {
    #[serde(rename = "v1/build")]
    pub build: EndpointSchemaPair,
    #[serde(rename = "v1/execute")]
    pub execute: EndpointSchemaPair,
    #[serde(rename = "v1/tell_decoder")]
    pub tell_decoder: EndpointSchemaPair,
    #[serde(rename = "v1/get_image_info")]
    pub get_image_info: EndpointSchemaPair,
    #[serde(rename = "v1/get_scaled_image_info")]
    pub get_scaled_image_info: EndpointSchemaPair,
    #[serde(rename = "v1/estimate")]
    pub estimate: EndpointSchemaPair,
    #[serde(rename = "v1/capabilities")]
    pub capabilities: EndpointSchemaPair,
    #[serde(rename = "v1/context/capabilities")]
    pub context_capabilities: EndpointSchemaPair,
    #[serde(rename = "v1/context/restrict_security")]
    pub restrict_security: EndpointSchemaPair,
}

#[cfg(feature = "json-schema")]
#[cfg_attr(feature = "schema-export", derive(ToSchema))]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetJsonSchemasV1Response {
    pub schemas: AllJsonSchemasV1,
    /// JSON Schema for the `v1` error envelope (`JsonError`, with `data: "none"` and optional `error_details`).
    #[cfg_attr(feature = "schema-export", schema(value_type = Object))]
    pub error_schema: schemars::Schema,
}

// --- Handler Functions ---

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/build",
    request_body = Build001,
    responses(
        (status = 200, description = "Build successful", body = JsonAnswer<BuildV1Response>),
        (status = 400, description = "Invalid request, malformed image, or policy denial", body = JsonError),
        (status = 499, description = "Operation cancelled", body = JsonError),
        (status = 500, description = "Build failed", body = JsonError),
        (status = 504, description = "Operation timed out", body = JsonError)
    )
))]
pub(super) fn build(context: &mut Context, parsed: Build001) -> Result<BuildV1Response> {
    let job_result = context.build_inner(parsed).map_err(|e| e.track())?;
    Ok(BuildV1Response { job_result })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/get_image_info",
    request_body = GetImageInfo001,
    responses(
        (status = 200, description = "Image info retrieved", body = JsonAnswer<GetImageInfoV1Response>),
        (status = 400, description = "Invalid request, malformed image, or policy denial", body = JsonError),
        (status = 499, description = "Operation cancelled", body = JsonError),
        (status = 500, description = "Failed to get image info", body = JsonError),
        (status = 504, description = "Operation timed out", body = JsonError)
    )
))]
pub(super) fn get_image_info(
    context: &mut Context,
    data: GetImageInfo001,
) -> Result<GetImageInfoV1Response> {
    let io_id = data.io_id;
    let image_info = context
        .with_job_security(data.security, move |ctx| ctx.get_unscaled_rotated_image_info(io_id))
        .map_err(|e| e.track())?;
    Ok(GetImageInfoV1Response { image_info })
}

/// `v1/estimate` — predict peak memory for decoding `io_id` WITHOUT running,
/// mirroring the run-path `MemBudgetPolicy` decode gate
/// (`decode_codec working-set + exact w·h·4 frame buffer`). The optional
/// `format` request field is accepted and reserved for future encode-side
/// estimation, but is currently unused; results reflect decode peak memory only.
#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/estimate",
    request_body = EstimateEncode001,
    responses(
        (status = 200, description = "Decode peak memory estimate computed (encode-side format field reserved)", body = JsonAnswer<EncodeEstimate>),
        (status = 400, description = "Invalid request, malformed image, or policy denial", body = JsonError),
        (status = 499, description = "Operation cancelled", body = JsonError),
        (status = 500, description = "Failed to compute estimate", body = JsonError),
        (status = 504, description = "Operation timed out", body = JsonError)
    )
))]
pub(super) fn estimate(context: &mut Context, data: EstimateEncode001) -> Result<EncodeEstimate> {
    let io_id = data.io_id;
    let format = data.format;
    context.with_job_security(data.security, move |ctx| {
        let info = ctx.get_unscaled_rotated_image_info(io_id).map_err(|e| e.track())?;
        let w = info.image_width.max(0) as u32;
        let h = info.image_height.max(0) as u32;
        let buffer = (w as u64).saturating_mul(h as u64).saturating_mul(4);
        #[cfg(any(
            feature = "bmp",
            feature = "gif",
            feature = "tiff",
            feature = "ico",
            feature = "raw"
        ))]
        let (codec_avg, codec_max): (u64, u64) = {
            if let Ok(mut codec) = ctx.get_codec(io_id)
                && let Ok(decoder) = codec.ensure_decoder(ctx)
                && let Some(zd) =
                    decoder.as_any().downcast_ref::<crate::codecs::zen_decoder::ZenDecoder>()
            {
                let mut env = zc::estimate::ComputeEnvironment::host();
                if let Some(n) = ctx.current_security().max_threads {
                    env = env.with_cores(n as usize);
                }
                let est = zd.estimate_decode(&env, w, h);
                let avg = est.peak_memory_bytes_est().unwrap_or(0);
                (avg, est.peak_memory_bytes_max().unwrap_or(avg))
            } else {
                (0, 0)
            }
        };
        #[cfg(not(any(
            feature = "bmp",
            feature = "gif",
            feature = "tiff",
            feature = "ico",
            feature = "raw"
        )))]
        let (codec_avg, codec_max): (u64, u64) = (0, 0);
        let _ = &format;
        Ok(EncodeEstimate {
            width: w,
            height: h,
            peak_avg_bytes: codec_avg.saturating_add(buffer),
            peak_max_bytes: codec_max.saturating_add(buffer),
        })
    })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/get_scaled_image_info",
    request_body = GetImageInfo001,
    responses(
        (status = 200, description = "Scaled image info retrieved", body = JsonAnswer<GetScaledImageInfoV1Response>),
        (status = 400, description = "Invalid request, malformed image, or policy denial", body = JsonError),
        (status = 499, description = "Operation cancelled", body = JsonError),
        (status = 500, description = "Failed to get scaled image info", body = JsonError),
        (status = 504, description = "Operation timed out", body = JsonError)
    )
))]
pub(super) fn get_scaled_image_info(
    context: &mut Context,
    data: GetImageInfo001,
) -> Result<GetScaledImageInfoV1Response> {
    let io_id = data.io_id;
    let image_info = context
        .with_job_security(data.security, move |ctx| ctx.get_scaled_rotated_image_info(io_id))
        .map_err(|e| e.track())?;
    Ok(GetScaledImageInfoV1Response { image_info })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/tell_decoder",
    request_body = TellDecoder001,
    responses(
        (status = 200, description = "Decoder hints applied", body = JsonAnswer<TellDecoderV1Response>), // No data payload
        (status = 400, description = "Invalid request or decoder policy denial", body = JsonError),
        (status = 499, description = "Operation cancelled", body = JsonError),
        (status = 500, description = "Failed to apply decoder hints", body = JsonError),
        (status = 504, description = "Operation timed out", body = JsonError)
    )
))]
pub(super) fn tell_decoder(
    context: &mut Context,
    data: TellDecoder001,
) -> Result<TellDecoderV1Response> {
    context.tell_decoder(data.io_id, data.command).map_err(|e| e.track())?;
    Ok(TellDecoderV1Response {})
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/execute",
    request_body = Execute001,
    responses(
        (status = 200, description = "Execution successful", body = JsonAnswer<ExecuteV1Response>),
        (status = 400, description = "Invalid request, malformed image, or policy denial", body = JsonError),
        (status = 499, description = "Operation cancelled", body = JsonError),
        (status = 500, description = "Execution failed", body = JsonError),
        (status = 504, description = "Operation timed out", body = JsonError)
    )
))]
pub(super) fn execute(context: &mut Context, parsed: Execute001) -> Result<ExecuteV1Response> {
    let job_result = context.execute_inner(parsed).map_err(|e| e.track())?;
    Ok(ExecuteV1Response { job_result })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/get_version_info",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Version info retrieved", body = JsonAnswer<GetVersionInfoV1Response>),
        (status = 500, description = "Failed to get version info", body = JsonError)
    )
))]
pub(super) fn get_version_info() -> Result<GetVersionInfoV1Response> {
    let version_info = Context::get_version_info_static().map_err(|e| e.track())?;
    Ok(GetVersionInfoV1Response { version_info })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/riapi/latest/get",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "RIAPI schema retrieved", body = JsonAnswer<GetRiapiSchemaV1Response>),
        (status = 500, description = "Failed to get RIAPI schema", body = JsonError)
    )
))]
pub(crate) fn get_riapi_schema() -> Result<GetRiapiSchemaV1Response> {
    let schema = imageflow_riapi::ir4::get_query_string_schema()
        .map_err(|e| nerror!(ErrorKind::InternalError, "{}", e))?;
    Ok(GetRiapiSchemaV1Response { schema })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/riapi/latest/list_keys",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Supported RIAPI keys listed", body = JsonAnswer<ListRiapiKeysV1Response>),
        (status = 500, description = "Failed to list keys", body = JsonError)
    )
))]
pub(super) fn list_riapi_keys() -> Result<ListRiapiKeysV1Response> {
    let schema = imageflow_riapi::ir4::get_query_string_keys()
        .map_err(|e| nerror!(ErrorKind::InternalError, "{}", e))?;
    Ok(ListRiapiKeysV1Response { schema })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/riapi/v1/keys",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Understood RIAPI keys per backend, each with a version identifier", body = JsonAnswer<ListRiapiKeysByBackendV1Response>),
        (status = 500, description = "Failed to list keys", body = JsonError)
    )
))]
pub(super) fn list_riapi_keys_by_backend() -> Result<ListRiapiKeysByBackendV1Response> {
    // Only the v2 (imageflow_riapi) backend lives in this repository today; a
    // zen-node backend is listed here once imageflow depends on it.
    Ok(ListRiapiKeysByBackendV1Response {
        backends: imageflow_riapi::ir4::get_query_string_keys_by_backend(),
    })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/formats/v1/decodable",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Formats the context can decode, with the decoder implementations behind each", body = JsonAnswer<ListDecodableFormatsV1Response>),
        (status = 500, description = "Failed to list decodable formats", body = JsonError)
    )
))]
pub(super) fn list_decodable_formats(context: &Context) -> Result<ListDecodableFormatsV1Response> {
    Ok(ListDecodableFormatsV1Response { formats: context.effective_codecs().decodable_formats() })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/capabilities",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Static library-baseline capabilities (formats, codecs, presets, RIAPI keys)", body = JsonAnswer<json_messages::CapabilitiesV1Response>),
        (status = 400, description = "Invalid request JSON", body = JsonError),
        (status = 500, description = "Failed to query capabilities", body = JsonError)
    )
))]
pub(super) fn get_capabilities() -> Result<json_messages::CapabilitiesV1Response> {
    crate::codecs::capabilities::build_library_capabilities()
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/context/capabilities",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Context-effective capabilities reflecting EnabledCodecs and trusted security restrictions", body = JsonAnswer<json_messages::ContextCapabilitiesV1Response>),
        (status = 400, description = "Invalid request JSON", body = JsonError),
        (status = 500, description = "Failed to query context capabilities", body = JsonError)
    )
))]
pub(super) fn get_context_capabilities(
    context: &Context,
) -> Result<json_messages::ContextCapabilitiesV1Response> {
    crate::codecs::capabilities::build_context_capabilities(context)
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/context/restrict_security",
    request_body = json_messages::RestrictSecurity001,
    responses(
        (status = 200, description = "Effective monotonic security ceiling locked onto the context (scalar limits intersect by min; allowlists intersect; denylists union)", body = JsonAnswer<json_messages::RestrictSecurityV1Response>),
        (status = 400, description = "Invalid security input (e.g. allow_io_filename: true when disallowed, max_threads: 0, unknown allow entry, or unknown/mismatched @preset)", body = JsonError),
        (status = 500, description = "Failed to apply security restriction", body = JsonError)
    )
))]
pub(super) fn restrict_security(
    context: &mut Context,
    data: json_messages::RestrictSecurity001,
) -> Result<json_messages::RestrictSecurityV1Response> {
    let unrecognized_deny = data
        .security
        .codec_restrictions
        .as_deref()
        .map(crate::codecs::capabilities::collect_unrecognized_deny_tokens)
        .unwrap_or_default();
    context.set_trusted_policy(data.security).map_err(|e| e.track())?;
    Ok(json_messages::RestrictSecurityV1Response {
        effective_security: context.current_security().clone(),
        unrecognized_deny,
    })
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/riapi/latest/validate",
    request_body = ValidateQueryString,
    responses(
        (status = 200, description = "RIAPI query string validation results", body = JsonAnswer<ValidateRiapiQueryStringV1Response>),
        (status = 500, description = "Validation failed", body = JsonError)
    )
))]
pub(super) fn validate_riapi_query_string(
    data: ValidateQueryString,
) -> Result<ValidateRiapiQueryStringV1Response> {
    let results = imageflow_riapi::ir4::validate_query_string(data.query_string)
        .map_err(|e| nerror!(ErrorKind::InternalError, "{}", e))?;
    Ok(ValidateRiapiQueryStringV1Response { results })
}

// --- Main OpenAPI Documentation Struct ---
#[cfg(feature = "schema-export")]
#[derive(::utoipa::OpenApi)]
#[openapi(
    paths(
        build,
        get_image_info,
        get_scaled_image_info,
        estimate,
        tell_decoder,
        execute,
        get_version_info,
        get_capabilities,
        get_context_capabilities,
        restrict_security,
        get_riapi_schema,
        list_riapi_keys,
        validate_riapi_query_string,
        list_riapi_keys_by_backend,
        list_decodable_formats,
        get_openapi_schema_json,
        list_schema_endpoints,
        #[cfg(feature = "json-schema")]
        get_json_schemas_v1,
    ),
    components(
        schemas(
            // Generic Response Wrappers
            JsonAnswer<BuildV1Response>, BuildV1Response,
            JsonAnswer<GetImageInfoV1Response>, GetImageInfoV1Response,
            JsonAnswer<GetScaledImageInfoV1Response>, GetScaledImageInfoV1Response,
            JsonAnswer<EncodeEstimate>, EncodeEstimate, EstimateEncode001,
            JsonAnswer<TellDecoderV1Response>, TellDecoderV1Response,
            JsonAnswer<ExecuteV1Response>, ExecuteV1Response,
            JsonAnswer<GetVersionInfoV1Response>, GetVersionInfoV1Response,
            JsonAnswer<json_messages::CapabilitiesV1Response>, json_messages::CapabilitiesV1Response,
            JsonAnswer<json_messages::ContextCapabilitiesV1Response>, json_messages::ContextCapabilitiesV1Response,
            json_messages::AbiVersion, json_messages::LibraryCapabilityScope, json_messages::ContextCapabilityScope,
            json_messages::FormatCapability, json_messages::CodecCapability,
            JsonAnswer<json_messages::RestrictSecurityV1Response>, json_messages::RestrictSecurityV1Response,
            json_messages::RestrictSecurity001,
            json_messages::ErrorDetails,
            ErrorDataNone,
            JsonAnswer<String>,
            JsonAnswer<GetRiapiSchemaV1Response>, GetRiapiSchemaV1Response,
            JsonAnswer<ListRiapiKeysV1Response>, ListRiapiKeysV1Response,
            JsonAnswer<ValidateRiapiQueryStringV1Response>, ValidateRiapiQueryStringV1Response,
            JsonAnswer<ListRiapiKeysByBackendV1Response>, ListRiapiKeysByBackendV1Response,
            json_messages::RiapiKeysBackend,
            JsonAnswer<ListDecodableFormatsV1Response>, ListDecodableFormatsV1Response,
            json_messages::DecodableFormat, json_messages::FormatDecoder,
            JsonAnswer<ListSchemaEndpointsResponse>, ListSchemaEndpointsResponse,
            JsonAnswer<GetJsonSchemasV1Response>, GetJsonSchemasV1Response,
            EndpointSchemaPair, AllJsonSchemasV1,
            JsonError,

            // Core Request/Response types from imageflow_types (referenced by handlers/structs above)
            Response001, // Still useful to include the base structure
            ResponsePayload,
            ImageInfo,
            JobResult, EncodeResult, DecodeResult, ResultBytes, BuildPerformance, FramePerformance, NodePerf,
            VersionInfo,
            json_messages::QueryStringSchema, json_messages::QueryStringSchemaKey, json_messages::QueryStringDescription,
            json_messages::QueryStringSchemaValue, json_messages::QueryStringSchemaValueValidation, json_messages::QueryStringSchemaValueRange,
            json_messages::QueryStringSchemaExample, json_messages::QueryStringSchemaKeyGroup, json_messages::QueryStringSchemaMarkdownPage,
            json_messages::QueryStringValidationResults, json_messages::QueryStringValidationIssue, json_messages::QueryStringValidationIssueKind,
            Build001, Build001Config, Build001GraphRecording, ExecutionSecurity, FrameSizeLimit,
            MemBudgetPolicy, CodecRestrictions, AllowDenyList, JobOptions,
            IoObject, IoDirection, IoEnum,
            Framewise, Graph, Node, Edge, EdgeKind,
            Constraint, ConstraintMode, ConstraintGravity, Color, ColorSrgb,
            ResampleHints, Filter, ScalingFloatspace, ResampleWhen, SharpenWhen,
            Watermark, WatermarkConstraintBox, WatermarkConstraintMode,
            CompositingMode, RoundCornersMode, CommandStringKind, PixelFormat,
            SmartCropFocus, SmartCropMode, FocusRegion,
            ColorFilterSrgb,
            EncoderPreset, QualityProfile, BoolKeep, AllowedFormats, EncoderHints,
            JpegEncoderHints, JpegEncoderStyle, PngEncoderHints, PngEncoderStyle, PngBitDepth,
            WebpEncoderHints, GifEncoderHints,
            GetImageInfo001,
            TellDecoder001, DecoderCommand, JpegRestorationMode, JpegIDCTDownscaleHints, WebPDecoderHints,
            Execute001,
            ValidateQueryString,
            EmptyRequest,
        )
    ),
    modifiers(&SchemaNamer),
    tags(
        (name = "Imageflow V1", description = "Imageflow JSON API operations (V1)")
    ),
    info(
        title = "libimageflow JSON API",
        version = "v1",
        // description = Some(include_str!("../../docs/src/json/api_description.md")), // TODO: Create this file
        contact(
            name = "Imazen",
            url = "https://imazen.io",
            email = "support@imazen.io"
        ),
        license(
            name = "AGPL 3.0 / Commercial",
            url = "https://imazen.io/pricing"
        )
    ),
    servers(
        (url = "/", description = "Relative path for FFI/tool interaction (simulated server)")
    )
)]
pub struct ApiDoc;

// static bool if schema-export is enabled
#[cfg(feature = "schema-export")]
pub static OPENAPI_SCHEMA_ENABLED: bool = true;

#[cfg(not(feature = "schema-export"))]
pub static OPENAPI_SCHEMA_ENABLED: bool = false;

// static bool if schema-export is enabled
use std::sync::Mutex;
static OPENAPI_SCHEMA_JSON: Mutex<String> = Mutex::new(String::new());

#[cfg(feature = "schema-export")]
pub fn get_openapi_schema_json_inner() -> Result<String> {
    generate_openapi_schema_json_cached()
}
#[cfg(not(feature = "schema-export"))]
pub fn get_openapi_schema_json_inner() -> Result<String> {
    load_embedded_openapi_schema_json()
}

#[cfg(feature = "schema-export")]
pub fn generate_openapi_schema_json_cached() -> Result<String> {
    let mut schema = OPENAPI_SCHEMA_JSON.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if schema.is_empty() {
        *schema = generate_openapi_schema_json()?;
    }
    Ok(schema.clone())
}
#[cfg(feature = "schema-export")]
pub fn generate_openapi_schema_json() -> Result<String> {
    //Use an atomic or something to cache the result
    use ApiDoc;
    ApiDoc::openapi().to_pretty_json().map_err(|e| nerror!(ErrorKind::InternalError, "{}", e))
}

const OPENAPI_SCHEMA_V1_JSON_NAME: &str = "openapi_schema_v1.json";
const OPENAPI_SCHEMA_V1_JSON: &str = include_str!("openapi_schema_v1.json");
const OPENAPI_SCHEMA_V1_JSON_HASH: &str = include_str!("openapi_schema_v1.json.hash");
const OPENAPI_SCHEMA_V1_JSON_HASH_NAME: &str = "openapi_schema_v1.json.hash";

#[cfg(not(feature = "schema-export"))]
pub fn load_embedded_openapi_schema_json() -> Result<String> {
    Ok(OPENAPI_SCHEMA_V1_JSON.to_string())
}

#[cfg(test)]
static SCHEMA_SET_1: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/src/json");
#[cfg(test)]
static SCHEMA_SET_2: include_dir::Dir =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../imageflow_types/src");

#[cfg(test)]
fn hash_files_relevant_to_schema() -> String {
    let mut hasher = Xxh3::new();
    // Also include this file in the hash
    hasher.update(include_str!("v1.rs").as_bytes());
    for file in SCHEMA_SET_1.find("**/*.rs").unwrap() {
        hasher.update(file.as_file().unwrap().contents());
    }
    for file in SCHEMA_SET_2.find("**/*.rs").unwrap() {
        hasher.update(file.as_file().unwrap().contents());
    }
    format!("{:x}", hasher.digest128())
}

#[test]
fn hash_files_relevant_to_schema_and_compare() -> io::Result<()> {
    let embedded_hash = OPENAPI_SCHEMA_V1_JSON_HASH;
    let current_hash = hash_files_relevant_to_schema();
    let hash_name = OPENAPI_SCHEMA_V1_JSON_HASH_NAME;
    let schema_name = OPENAPI_SCHEMA_V1_JSON_NAME;

    if current_hash.as_str() != embedded_hash {
        schema_update(hash_name, schema_name)?;
    } else {
        println!("OpenAPI schema hash matches.");
    }

    Ok(())
}

#[cfg(all(not(feature = "schema-export"), test))]
pub fn schema_update(hash_name: &str, schema_name: &str) -> io::Result<()> {
    panic!(
        "OpenAPI schema definition is outdated. Please run `cargo test --features schema-export,json-schema`
         to regenerate the schema and hash file, then commit the changes to both '{}' and '{}'.",
         hash_name, schema_name
    );
}
#[cfg(all(feature = "schema-export", test))]
pub fn schema_update(hash_name: &str, schema_name: &str) -> io::Result<()> {
    let current_hash = hash_files_relevant_to_schema();

    eprintln!("Schema-relevant files changed. Regenerating OpenAPI schema and hash.");

    let new_schema_json =
        generate_openapi_schema_json().expect("Failed to generate OpenAPI schema JSON");

    let cargo_manifest_dir = env!("CARGO_MANIFEST_DIR");
    let current_dir = Path::new(cargo_manifest_dir).join("src/json/endpoints");

    let hash_file_path = current_dir.join(OPENAPI_SCHEMA_V1_JSON_HASH_NAME);
    let schema_file_path = current_dir.join(OPENAPI_SCHEMA_V1_JSON_NAME);
    // if current_dir doesn't exist, fail with a message
    if !current_dir.exists() {
        panic!("Current directory does not exist: {}", current_dir.display());
    }

    fs::write(&schema_file_path, &new_schema_json)?;
    eprintln!("Wrote updated schema to: {}", schema_file_path.display());

    fs::write(&hash_file_path, &current_hash)?;
    eprintln!("Wrote updated hash to: {}", hash_file_path.display());

    eprintln!(
        "OpenAPI schema ({}) and hash ({}) \
         were updated because relevant source files changed. Please review and commit \
         the changes.",
        schema_name, hash_name
    );

    Ok(())
}

fn get_create_doc_dir() -> std::path::PathBuf {
    let path = ::imageflow_types::version::crate_parent_folder().join(Path::new("target/doc"));
    let _ = std::fs::create_dir_all(&path);
    // Error { repr: Os { code: 17, message: "File exists" } }
    // The above can happen, despite the docs.
    path
}
#[test]
fn write_context_doc() {
    let path = get_create_doc_dir().join(Path::new("context_json_api.txt"));
    File::create(&path).unwrap().write_all(document_message().as_bytes()).unwrap();
}

fn document_message() -> String {
    let mut s = String::new();
    s.reserve(8000);
    s += "# JSON API - Context\n\n";
    s += "imageflow_context responds to these message methods\n\n";
    s += "## v1/build \n";
    s += "Example message body:\n";
    s += &serde_json::to_string_pretty(&Build001::example_with_steps()).unwrap();
    s += "\n\nExample response:\n";
    s += &serde_json::to_string_pretty(&Response001::example_job_result_encoded(
        2,
        200,
        200,
        "image/png",
        "png",
    ))
    .unwrap();
    s += "## v1/get_image_info \n";
    s += "Example message body:\n";
    s += &serde_json::to_string_pretty(&GetImageInfo001::example_get_image_info()).unwrap();
    s += "\nExample response:\n";
    s += &serde_json::to_string_pretty(&Response001::example_image_info()).unwrap();
    s += "\n\n";

    s += "## v1/tell_decoder \n";
    s += "Example message body:\n";
    s += &serde_json::to_string_pretty(&TellDecoder001::example_hints()).unwrap();
    s += "\nExample response:\n";
    s += &serde_json::to_string_pretty(&Response001::example_ok()).unwrap();
    s += "\n\n";

    s += "## v1/execute \n";
    s += "Example message body (with graph):\n";
    s += &serde_json::to_string_pretty(&Execute001::example_graph()).unwrap();
    s += "Example message body (with linear steps):\n";
    s += &serde_json::to_string_pretty(&Execute001::example_steps()).unwrap();
    s += "\nExample response:\n";
    s += &serde_json::to_string_pretty(&Response001::example_job_result_encoded(
        2,
        200,
        200,
        "image/jpg",
        "jpg",
    ))
    .unwrap();
    s += "\nExample failure response:\n";
    s += &serde_json::to_string_pretty(&Response001::example_error()).unwrap();
    s += "\n\n";

    s
}

// #[test]
fn test_handler() {
    let input_io = IoObject {
        io_id: 0,
        direction: IoDirection::In,

        io: IoEnum::BytesHex("FFD8FFE000104A46494600010101004800480000FFDB004300FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFC2000B080001000101011100FFC40014100100000000000000000000000000000000FFDA0008010100013F10".to_owned())
    };

    let output_io = IoObject { io_id: 1, direction: IoDirection::Out, io: IoEnum::OutputBuffer };

    let steps = vec![
        Node::Decode { io_id: 0, commands: None },
        Node::Resample2D { w: 20, h: 30, hints: None },
        Node::FlipV,
        Node::FlipH,
        Node::Rotate90,
        Node::Rotate180,
        Node::Rotate270,
        Node::Transpose,
        Node::ExpandCanvas {
            top: 2,
            left: 3,
            bottom: 4,
            right: 5,
            color: Color::Srgb(ColorSrgb::Hex("aeae22".to_owned())),
        },
        Node::FillRect {
            x1: 0,
            x2: 10,
            y1: 0,
            y2: 10,
            color: Color::Srgb(ColorSrgb::Hex("ffee00".to_owned())),
        },
        Node::Encode {
            io_id: 1,
            preset: EncoderPreset::LibjpegTurbo {
                quality: Some(90),
                optimize_huffman_coding: None,
                progressive: None,
                matte: None,
            },
        },
    ];

    let build = Build001 {
        builder_config: Some(Build001Config::default()),
        io: vec![input_io, output_io],
        framewise: Framewise::Steps(steps),
    };
    // This test is outdated as build_1 is deprecated in favor of handle_build/build_1_raw
    // let response = Context::create().unwrap().build_1(build);
}

#[test]
fn test_get_version_info() {
    let response = Context::create().unwrap().get_version_info().unwrap();

    assert!(!response.build_date.is_empty());
    assert!(!response.git_describe_always.is_empty());
    assert!(!response.last_git_commit.is_empty());
    assert!(!response.long_version_string.is_empty());
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    get,
    path = "/v1/schema/openapi/latest/get",
    responses(
        (status = 200, description = "OpenAPI schema JSON string wrapped in JsonAnswer", body = JsonAnswer<String>),
        (status = 500, description = "Failed to load OpenAPI schema", body = JsonError)
    )
))]
pub fn get_openapi_schema_json() -> Result<String> {
    get_openapi_schema_json_inner()
}

#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/list-schema-endpoints",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "List of available schema endpoints", body = JsonAnswer<ListSchemaEndpointsResponse>),
        (status = 500, description = "Failed to list schema endpoints", body = JsonError)
    )
))]
pub(super) fn list_schema_endpoints() -> Result<ListSchemaEndpointsResponse> {
    let mut endpoints = vec![
        "/v1/schema/riapi/latest/get".to_string(),
        "/v1/schema/riapi/latest/list_keys".to_string(),
        "/v1/schema/riapi/latest/validate".to_string(),
        "/v1/schema/openapi/latest/get".to_string(),
        "/v1/schema/list-schema-endpoints".to_string(),
        "/v1/schema/formats/v1/decodable".to_string(),
        "/v1/schema/riapi/v1/keys".to_string(),
    ];
    if cfg!(feature = "json-schema") {
        endpoints.push("/v1/schema/json/latest/v1/all".to_string());
    }
    endpoints.sort();
    Ok(ListSchemaEndpointsResponse { endpoints })
}

#[cfg(feature = "json-schema")]
#[cfg_attr(feature = "schema-export", utoipa::path(
    post,
    path = "/v1/schema/json/latest/v1/all",
    request_body = EmptyRequest,
    responses(
        (status = 200, description = "Combined JSON schemas for V1 endpoints", body = JsonAnswer<GetJsonSchemasV1Response>),
        (status = 500, description = "Failed to generate JSON schemas", body = JsonError)
    )
))]
pub(super) fn get_json_schemas_v1() -> Result<GetJsonSchemasV1Response> {
    let schemas = AllJsonSchemasV1 {
        build: EndpointSchemaPair {
            input_schema: schema_for!(s::Build001),
            output_schema: schema_for!(BuildV1Response),
        },
        execute: EndpointSchemaPair {
            input_schema: schema_for!(s::Execute001),
            output_schema: schema_for!(ExecuteV1Response),
        },
        tell_decoder: EndpointSchemaPair {
            input_schema: schema_for!(s::TellDecoder001),
            output_schema: schema_for!(TellDecoderV1Response),
        },
        get_image_info: EndpointSchemaPair {
            input_schema: schema_for!(s::GetImageInfo001),
            output_schema: schema_for!(GetImageInfoV1Response),
        },
        get_scaled_image_info: EndpointSchemaPair {
            input_schema: schema_for!(s::GetImageInfo001),
            output_schema: schema_for!(GetScaledImageInfoV1Response),
        },
        estimate: EndpointSchemaPair {
            input_schema: schema_for!(s::EstimateEncode001),
            output_schema: schema_for!(s::EncodeEstimate),
        },
        capabilities: EndpointSchemaPair {
            input_schema: schema_for!(s::EmptyRequest),
            output_schema: schema_for!(s::json_messages::CapabilitiesV1Response),
        },
        context_capabilities: EndpointSchemaPair {
            input_schema: schema_for!(s::EmptyRequest),
            output_schema: schema_for!(s::json_messages::ContextCapabilitiesV1Response),
        },
        restrict_security: EndpointSchemaPair {
            input_schema: schema_for!(s::json_messages::RestrictSecurity001),
            output_schema: schema_for!(s::json_messages::RestrictSecurityV1Response),
        },
    };
    Ok(GetJsonSchemasV1Response { schemas, error_schema: schema_for!(JsonError) })
}
