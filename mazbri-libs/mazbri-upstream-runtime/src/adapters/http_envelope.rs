use crate::http_call::{HttpCall, append_query, join_url};
use crate::types::{BodyKind, ExecuteError};
use mazbri_core::BodyEncoding;

use super::crypto_wire::{apply_parts, open_response_body_strict, profile_with_slots, seal_body};
use super::{
    AdapterCtx, AdapterOutcome, apply_ok_and_unwrap, can_passthrough_raw_json, parse_json_body,
    try_take_valid_raw_json, wrap_by_name,
};

pub async fn invoke(ctx: &AdapterCtx<'_>) -> Result<AdapterOutcome, ExecuteError> {
    let spec = &*ctx.input.spec;
    let skip_validate = ctx.input.spec_validated;
    let method = spec.request.method.as_str();
    let path = spec.request.path.as_str();
    let mut query = super::merge_request_query(ctx.auth, spec);
    let mut headers = super::merge_request_headers(ctx.auth, spec);

    let body = build_envelope_body(ctx, &mut headers, &mut query)?;

    let url = append_query(&join_url(ctx.base_url, path), &query);
    let mut response = super::dispatch_http(
        ctx,
        HttpCall {
            method,
            url: &url,
            headers,
            body,
            timeout: ctx.timeout,
        },
    )
    .await?;
    if ctx.is_reject_status(response.status) {
        return Ok(AdapterOutcome::raw(response));
    }

    if spec.crypto.is_none()
        && can_passthrough_raw_json(ctx, spec)
        && let Some(raw_json) =
            try_take_valid_raw_json(&mut response, ctx.needs_raw_body_for_invalidation())
    {
        return Ok(AdapterOutcome {
            auth_rejection: None,
            response,
            payload: serde_json::Value::Null,
            raw_payload_json: Some(raw_json),
            biz_error: None,
        });
    }

    let decrypted;
    let body_slice: &[u8] = if let Some(profile) = spec.crypto.as_ref() {
        decrypted = open_response_body_strict(
            &response.body,
            &response.headers,
            profile,
            ctx.pipeline_keys,
            ctx.registry,
            &[],
            skip_validate,
        )?;
        &decrypted
    } else {
        &response.body
    };
    let json = parse_json_body(body_slice)?;
    let (payload, biz_error) = apply_ok_and_unwrap(&json, spec)?;
    Ok(AdapterOutcome {
        auth_rejection: None,
        response,
        payload,
        raw_payload_json: None,
        biz_error,
    })
}

fn build_envelope_body(
    ctx: &AdapterCtx<'_>,
    headers: &mut std::collections::HashMap<String, String>,
    query: &mut Vec<(String, String)>,
) -> Result<Option<BodyKind>, ExecuteError> {
    let spec = &*ctx.input.spec;
    let skip_validate = ctx.input.spec_validated;
    let method = spec.request.method.as_str();
    if matches!(
        spec.request.body_encoding,
        BodyEncoding::Form | BodyEncoding::Multipart
    ) {
        return Err(ExecuteError::SpecInvalid(format!(
            "adapter http_envelope does not support body_encoding={}",
            spec.request.body_encoding.as_str()
        )));
    }
    if spec.request.body_encoding == BodyEncoding::None {
        return Ok(None);
    }
    if let Some(profile) = spec.crypto.as_ref() {
        let wrapped = wrap_by_name(spec, &ctx.input.payload)?;
        let raw = if wrapped.is_null() {
            b"{}".to_vec()
        } else {
            serde_json::to_vec(&wrapped)
                .map_err(|e| ExecuteError::SpecInvalid(format!("wrap json: {e}")))?
        };
        let effective_profile = profile_with_slots(profile, false);
        let sealed = seal_body(
            &raw,
            &effective_profile,
            ctx.pipeline_keys,
            ctx.registry,
            &[],
            skip_validate,
        )?;
        let wire = apply_parts(headers, query, &sealed)?;
        if matches!(wire, Some(BodyKind::Form(_))) {
            super::force_urlencoded_content_type(headers);
        } else {
            super::apply_json_content_type_override(headers, spec);
        }
        return Ok(wire);
    }
    if !ctx.trace_enabled()
        && !method.eq_ignore_ascii_case("GET")
        && !method.eq_ignore_ascii_case("HEAD")
        && spec.request.body_encoding == BodyEncoding::Json
        && spec.wrap_name() == "none"
        && let Some(ref raw) = ctx.input.raw_payload_json
    {
        super::apply_json_content_type_override(headers, spec);
        return Ok(Some(BodyKind::Json(raw.clone())));
    }
    let wrapped = wrap_by_name(spec, &ctx.input.payload)?;
    let raw = if wrapped.is_null() {
        "{}".to_string()
    } else {
        serde_json::to_string(&wrapped)
            .map_err(|e| ExecuteError::SpecInvalid(format!("wrap json: {e}")))?
    };
    super::apply_json_content_type_override(headers, spec);
    Ok(Some(BodyKind::Json(raw)))
}
