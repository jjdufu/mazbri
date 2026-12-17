use super::{
    ApiError, AuditAction, AuditLogRequest, AuditResourceType, AuditService, Decimal,
    DraftGateItem, FromStr, GATE_TTL_HOURS, PgPool, PublishChannel, PublishRequest, PublishResult,
    RecentGateRun, RootMaterialKeyring, Row, SECRET_OWNER_KIND_CHANNEL, SECRET_OWNER_KIND_DRAFT,
    SECRET_OWNER_KIND_SUPPLIER, SsrfChecker, SupplierConfig, Uuid, apply_env_str,
    apply_env_to_supplier_config, build_workbench_spec, channel_config_with_egress,
    connector_metrics, endpoint_by_id, evaluate_endpoint_gates, guard_endpoints_tls_mutation,
    guard_privileged_tls_mutation, info, mask_config_credentials, mask_endpoints_secrets,
    parse_workbench_env, repo, ssrf,
};
use mazbri_core::num::SaturatingFrom;

// ---------- Publish ----------

/// 发布成功后返回的调用示例（网关地址默认占位，配置 `tenant_gateway_url` 后自动填充）。
const DEFAULT_GATEWAY_HOST_PLACEHOLDER: &str = "https://<gateway-host>";

async fn notify_product_detail_if_granted(pool: &PgPool, supplier_id: Uuid, req: &PublishRequest) {
    let granted_tenants = req.mode == "full_onboarding"
        && req
            .authorization
            .as_ref()
            .is_some_and(|auth| auth.enabled && !auth.tenant_ids.is_empty());
    if granted_tenants
        && let Err(error) = mazbri_core::config_watch::bump_config_version_and_notify(
            pool,
            mazbri_core::config_watch::PRODUCT_DETAIL_VERSION_KEY,
        )
        .await
    {
        tracing::warn!(
            error = %error,
            supplier_id = %supplier_id,
            "Failed to bump product_detail_version after connector publish authorization grant"
        );
    }
}

fn build_sample_curl(tenant_gateway_url: Option<&str>) -> String {
    let base = tenant_gateway_url
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| !s.is_empty() && (s.starts_with("http://") || s.starts_with("https://")))
        .unwrap_or(DEFAULT_GATEWAY_HOST_PLACEHOLDER);
    format!(
        "curl -sS -X POST '{base}/api/v1/gateway' \\\n  -H 'Authorization: Bearer <access_token>' \\\n  -H 'Content-Type: application/json' \\\n  -d '{{\"product_id\":\"<product_id>\",\"method\":\"POST\",\"path\":\"<path>\",\"body\":{{}}}}'"
    )
}

async fn load_tenant_gateway_url(admin_db: &PgPool) -> Option<String> {
    let val: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tenant_gateway_url'")
            .fetch_optional(admin_db)
            .await
            .ok()
            .flatten();
    val.and_then(|v| v.as_str().map(str::to_string))
}

/// `publish_draft` 的入参。
pub struct PublishDraftParams<'a> {
    pub admin_db: &'a PgPool,
    pub audit: &'a AuditService,
    /// `[ssrf]` 配置生成的 checker，用于发布前 URL 预检。
    pub ssrf: &'a SsrfChecker,
    /// 写入态商业根密钥环：用于将草稿 AAD 密文重密封为目标 `supplier` / `channel` 归属 AAD。
    pub keyring: &'a RootMaterialKeyring,
    pub id: Uuid,
    pub req: PublishRequest,
    pub actor: &'a str,
    pub user_id: Uuid,
    pub can_force_publish: bool,
    pub is_super_admin: bool,
    pub client_ip: Option<String>,
}

/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub async fn publish_draft(
    pool: &PgPool,
    params: PublishDraftParams<'_>,
) -> Result<PublishResult, ApiError> {
    let PublishDraftParams {
        admin_db,
        audit,
        ssrf: checker,
        keyring,
        id,
        req,
        actor,
        user_id,
        can_force_publish,
        is_super_admin,
        client_ip,
    } = params;
    let PreparedPublish {
        draft,
        env,
        publish_cfg,
        expanded_url,
    } = prepare_publish(pool, checker, id, &req, can_force_publish, is_super_admin).await?;

    let (supplier_code, name) = supplier_identity(&req)?;

    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::internal(format!("begin tx: {e}")))?;

    let (supplier_id, config_value) = upsert_supplier(
        &mut tx,
        UpsertSupplierParams {
            keyring,
            draft_id: draft.id,
            draft_linked_supplier_id: draft.linked_supplier_id,
            supplier_code,
            name,
            expanded_url: &expanded_url,
            status: &req.supplier.status,
            publish_cfg: &publish_cfg,
            is_super_admin,
        },
    )
    .await?;

    let ctx = ChannelBuildCtx {
        draft_id: draft.id,
        keyring,
        endpoints: &draft.endpoints,
        env: &env,
        cfg: &publish_cfg,
        upstream_url: &expanded_url,
        ssrf: checker,
        is_super_admin,
    };
    let (channel_ids, channels_snapshot) =
        publish_channels(&mut tx, supplier_id, &req, &ctx).await?;

    let (route_rule_id, binding_ids) = if req.mode == "full_onboarding" {
        let (rid, bids) = publish_route(&mut tx, id, supplier_id, &req, &channel_ids).await?;
        (Some(rid), bids)
    } else {
        (None, Vec::new())
    };

    let (version_id, version_no) = record_publish_version(
        &mut tx,
        &draft,
        supplier_id,
        &config_value,
        serde_json::Value::Array(channels_snapshot),
        &req,
        actor,
    )
    .await?;

    tx.commit()
        .await
        .map_err(|e| ApiError::internal(format!("commit: {e}")))?;

    Ok(finalize_publish_result(
        pool,
        admin_db,
        audit,
        FinalizePublishArgs {
            user_id,
            draft_id: id,
            req: &req,
            supplier_id,
            supplier_code,
            channel_ids,
            route_rule_id,
            binding_ids,
            version_id,
            version_no,
            client_ip,
            config_value,
        },
    )
    .await)
}

struct FinalizePublishArgs<'a> {
    user_id: Uuid,
    draft_id: Uuid,
    req: &'a PublishRequest,
    supplier_id: Uuid,
    supplier_code: &'a str,
    channel_ids: Vec<Uuid>,
    route_rule_id: Option<Uuid>,
    binding_ids: Vec<Uuid>,
    version_id: Uuid,
    version_no: i32,
    client_ip: Option<String>,
    config_value: serde_json::Value,
}

async fn finalize_publish_result(
    pool: &PgPool,
    admin_db: &PgPool,
    audit: &crate::audit::AuditService,
    args: FinalizePublishArgs<'_>,
) -> PublishResult {
    notify_product_detail_if_granted(pool, args.supplier_id, args.req).await;
    let route_version = current_route_version(pool).await;
    let warnings = force_publish_warnings(args.req);
    audit.log(publish_audit_request(&PublishAuditInfo {
        user_id: args.user_id,
        draft_id: args.draft_id,
        req: args.req,
        supplier_id: args.supplier_id,
        supplier_code: args.supplier_code,
        channel_ids: &args.channel_ids,
        version_id: args.version_id,
        version_no: args.version_no,
        route_version,
        client_ip: args.client_ip,
        config_value: args.config_value,
    }));
    info!(
        supplier_id = %args.supplier_id,
        version_no = args.version_no,
        "Connector publish completed"
    );
    let sample_curl = Some(build_sample_curl(
        load_tenant_gateway_url(admin_db).await.as_deref(),
    ));
    connector_metrics::record_publish(&args.req.mode, args.req.options.force.force_publish, true);
    PublishResult {
        supplier_id: args.supplier_id,
        channel_ids: args.channel_ids,
        route_rule_id: args.route_rule_id,
        binding_ids: args.binding_ids,
        route_version: Some(route_version),
        version_id: args.version_id,
        version_no: args.version_no,
        warnings,
        sample_curl,
    }
}

pub(super) fn auto_channels_from_endpoints(endpoints: &serde_json::Value) -> Vec<PublishChannel> {
    let Some(arr) = endpoints.as_array() else {
        return vec![PublishChannel {
            endpoint_id: None,
            channel_code: "DEFAULT".into(),
            name: "default".into(),
            path_prefix: "/".into(),
            cost_price: None,
            qps_limit: Some(0),
        }];
    };
    if arr.is_empty() {
        return vec![PublishChannel {
            endpoint_id: None,
            channel_code: "DEFAULT".into(),
            name: "default".into(),
            path_prefix: "/".into(),
            cost_price: None,
            qps_limit: Some(0),
        }];
    }
    arr.iter()
        .enumerate()
        .map(|(i, ep)| {
            let id = ep
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let name = ep
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("endpoint")
                .to_string();
            let path = ep
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("/")
                .to_string();
            let code = ep.get("channel_code").and_then(|v| v.as_str()).map_or_else(
                || {
                    let base: String = name
                        .chars()
                        .filter(char::is_ascii_alphanumeric)
                        .collect::<String>()
                        .to_uppercase();
                    if base.is_empty() {
                        format!("EP{}", i + 1)
                    } else {
                        base.chars().take(20).collect()
                    }
                },
                std::string::ToString::to_string,
            );
            let path_prefix = ep
                .get("path_prefix")
                .and_then(|v| v.as_str())
                .unwrap_or(path.as_str())
                .to_string();
            let cost_price = ep.get("cost_price").and_then(|v| {
                v.as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| v.as_f64().map(|n| n.to_string()))
            });
            let qps_limit = ep
                .get("qps_limit")
                .and_then(serde_json::Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .or(Some(0));
            PublishChannel {
                endpoint_id: if id.is_empty() { None } else { Some(id) },
                channel_code: code,
                name,
                path_prefix,
                cost_price,
                qps_limit,
            }
        })
        .collect()
}

/// 构建渠道配置所需的上下文。
struct ChannelBuildCtx<'a> {
    draft_id: Uuid,
    keyring: &'a RootMaterialKeyring,
    endpoints: &'a serde_json::Value,
    env: &'a std::collections::HashMap<String, String>,
    cfg: &'a SupplierConfig,
    upstream_url: &'a str,
    ssrf: &'a SsrfChecker,
    is_super_admin: bool,
}

fn check_publish_gates(
    items: &[DraftGateItem],
    req: &PublishRequest,
    can_force_publish: bool,
) -> Result<(), ApiError> {
    let missing: Vec<&DraftGateItem> = items.iter().filter(|i| !i.met).collect();
    if !missing.is_empty() {
        if req.options.force.force_publish {
            if !can_force_publish {
                return Err(ApiError::Forbidden);
            }
            if req
                .options
                .force
                .force_reason
                .as_deref()
                .map(str::trim)
                .as_ref()
                .is_none_or(|s| s.is_empty())
            {
                return Err(ApiError::validation("force_publish 需要 force_reason"));
            }
        } else {
            let detail = missing
                .iter()
                .map(|i| format!("{} {}", i.endpoint_key, i.reason))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(ApiError::validation(format!("GATE_NOT_MET: {detail}")));
        }
    }

    Ok(())
}

struct UpsertSupplierParams<'a> {
    keyring: &'a RootMaterialKeyring,
    draft_id: Uuid,
    draft_linked_supplier_id: Option<Uuid>,
    supplier_code: &'a str,
    name: &'a str,
    expanded_url: &'a str,
    status: &'a str,
    publish_cfg: &'a SupplierConfig,
    is_super_admin: bool,
}

async fn upsert_supplier(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    params: UpsertSupplierParams<'_>,
) -> Result<(Uuid, serde_json::Value), ApiError> {
    // 事务内行锁查询：校验草稿归属（draft.linked_supplier_id == Some(existing.id)）与特权 TLS 守卫
    let existing: Option<(Uuid, serde_json::Value)> =
        sqlx::query_as("SELECT id, config FROM suppliers WHERE supplier_code = $1 FOR UPDATE")
            .bind(params.supplier_code)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|e| ApiError::internal(format!("lookup supplier: {e}")))?;

    let target_supplier_id = existing.as_ref().map_or_else(Uuid::now_v7, |(sid, _)| *sid);
    let mut supplier_cfg = params.publish_cfg.clone();
    if supplier_cfg.has_non_empty_secrets() {
        supplier_cfg = supplier_cfg
            .decrypt_credentials_for_runtime(
                params.keyring,
                SECRET_OWNER_KIND_DRAFT,
                &params.draft_id.to_string(),
            )
            .map_err(|e| ApiError::internal(format!("decrypt draft supplier credentials: {e}")))?
            .encrypt_credentials_for_storage(
                params.keyring,
                SECRET_OWNER_KIND_SUPPLIER,
                &target_supplier_id.to_string(),
            )
            .map_err(|e| ApiError::internal(format!("encrypt supplier credentials: {e}")))?;
    }
    let config_value = supplier_cfg
        .to_json_value()
        .map_err(|e| ApiError::validation(e.to_string()))?;

    let supplier_id: Uuid = if let Some((sid, existing_cfg)) = existing {
        if params.draft_linked_supplier_id != Some(sid) {
            return Err(ApiError::SupplierCodeExists(
                params.supplier_code.to_string(),
            ));
        }
        guard_privileged_tls_mutation(
            Some(&config_value),
            Some(&existing_cfg),
            params.is_super_admin,
        )?;
        sqlx::query(
            r"
            UPDATE suppliers SET
                name = $2, upstream_url = $3,
                status = $4, config = $5, updated_at = NOW()
            WHERE id = $1
            ",
        )
        .bind(sid)
        .bind(params.name)
        .bind(params.expanded_url)
        .bind(params.status)
        .bind(&config_value)
        .execute(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("update supplier: {e}")))?;
        sid
    } else {
        guard_privileged_tls_mutation(Some(&config_value), None, params.is_super_admin)?;
        sqlx::query_scalar(
            r"
            INSERT INTO suppliers (id, supplier_code, name, upstream_url, status, config)
            VALUES ($1,$2,$3,$4,$5,$6) RETURNING id
            ",
        )
        .bind(target_supplier_id)
        .bind(params.supplier_code)
        .bind(params.name)
        .bind(params.expanded_url)
        .bind(params.status)
        .bind(&config_value)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("insert supplier: {e}")))?
    };

    Ok((supplier_id, config_value))
}

/// 按发布模式写入渠道；返回渠道 id 与快照。
async fn publish_channels(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    supplier_id: Uuid,
    req: &PublishRequest,
    ctx: &ChannelBuildCtx<'_>,
) -> Result<(Vec<Uuid>, Vec<serde_json::Value>), ApiError> {
    let mut channel_ids = Vec::new();
    let mut channels_snapshot = Vec::new();
    if req.mode == "supplier_channels" || req.mode == "full_onboarding" {
        let channels = if req.channels.is_empty() {
            auto_channels_from_endpoints(ctx.endpoints)
        } else {
            req.channels.clone()
        };
        for ch in &channels {
            let (cid, snapshot) = publish_channel(tx, supplier_id, ch, ctx).await?;
            channel_ids.push(cid);
            channels_snapshot.push(snapshot);
        }
    }
    Ok((channel_ids, channels_snapshot))
}

async fn validate_transparent_channel_egress(
    ssrf: &SsrfChecker,
    egress: &mazbri_core::ChannelEgressSpec,
) -> Result<(), ApiError> {
    mazbri_core::validate_egress_spec(egress)
        .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))?;
    ssrf::validate_public_http_url(ssrf, &egress.base_url)
        .await
        .map_err(|e| ApiError::validation(format!("SSRF_BLOCKED: {e}")))?;
    if let Some(token_url) = egress
        .auth
        .as_ref()
        .and_then(|a| a.token_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ssrf::validate_public_http_url(ssrf, token_url)
            .await
            .map_err(|e| ApiError::validation(format!("SSRF_BLOCKED token_url: {e}")))?;
    }
    Ok(())
}

/// 校验并写入单个渠道；返回渠道 id 与快照。
async fn publish_channel(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    supplier_id: Uuid,
    ch: &PublishChannel,
    ctx: &ChannelBuildCtx<'_>,
) -> Result<(Uuid, serde_json::Value), ApiError> {
    let channel_code = ch.channel_code.trim();
    if channel_code.is_empty() {
        return Err(ApiError::validation("channel_code 不能为空"));
    }
    let cost = match &ch.cost_price {
        Some(s) => Decimal::from_str(s.trim())
            .map_err(|e| ApiError::validation(format!("cost_price: {e}")))?,
        None => Decimal::ZERO,
    };
    let qps = ch.qps_limit.unwrap_or(0);
    let path_prefix = if ch.path_prefix.trim().is_empty() {
        "/"
    } else {
        ch.path_prefix.trim()
    };
    let ep = endpoint_by_id(ctx.endpoints, ch.endpoint_id.as_deref());
    let empty_ep = serde_json::json!({});
    let built = build_workbench_spec(
        ep.unwrap_or(&empty_ep),
        ctx.env,
        Some(ctx.cfg),
        ctx.upstream_url,
    )?;
    let existing_ch: Option<(Uuid, Uuid, serde_json::Value)> = sqlx::query_as(
        "SELECT id, supplier_id, config FROM channels WHERE channel_code = $1 FOR UPDATE",
    )
    .bind(channel_code)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("lookup channel: {e}")))?;

    let target_channel_id = existing_ch
        .as_ref()
        .map_or_else(Uuid::now_v7, |(id, _, _)| *id);
    let egress = reseal_draft_egress_for_channel(built.spec, ctx, target_channel_id)?;
    if ctx.cfg.is_transparent() {
        validate_transparent_channel_egress(ctx.ssrf, &egress).await?;
    }

    let old_ch_cfg = existing_ch.as_ref().map(|(_, _, c)| c);
    let (existing_id, channel_config) =
        prepare_channel_upsert_config(supplier_id, channel_code, existing_ch.clone(), &egress)?;
    guard_privileged_tls_mutation(Some(&channel_config), old_ch_cfg, ctx.is_super_admin)?;

    let cid = if let Some(id) = existing_id {
        sqlx::query(
            r"
            UPDATE channels SET
                name = $2, path_prefix = $3,
                cost_price = $4, qps_limit = $5, config = $6,
                status = 'active', updated_at = NOW()
            WHERE id = $1
            ",
        )
        .bind(id)
        .bind(&ch.name)
        .bind(path_prefix)
        .bind(cost)
        .bind(qps)
        .bind(&channel_config)
        .execute(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("update channel: {e}")))?;
        id
    } else {
        sqlx::query_scalar(
            r"
            INSERT INTO channels
                (id, supplier_id, channel_code, name, path_prefix, cost_price, qps_limit,
                 config, status)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'active')
            RETURNING id
            ",
        )
        .bind(target_channel_id)
        .bind(supplier_id)
        .bind(channel_code)
        .bind(&ch.name)
        .bind(path_prefix)
        .bind(cost)
        .bind(qps)
        .bind(&channel_config)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("insert channel: {e}")))?
    };
    let snapshot = serde_json::json!({
        "channel_id": cid,
        "channel_code": channel_code,
        "name": ch.name,
        "path_prefix": path_prefix,
        "endpoint_id": ch.endpoint_id,
    });
    Ok((cid, snapshot))
}

fn reseal_draft_egress_for_channel(
    mut egress: mazbri_core::ChannelEgressSpec,
    ctx: &ChannelBuildCtx<'_>,
    target_channel_id: Uuid,
) -> Result<mazbri_core::ChannelEgressSpec, ApiError> {
    egress.tls = egress
        .tls
        .take()
        .and_then(mazbri_core::UpstreamTlsSpec::normalized);
    if egress
        .tls
        .as_ref()
        .and_then(|t| t.client_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty())
    {
        egress = egress
            .decrypt_secrets_for_runtime(
                ctx.keyring,
                SECRET_OWNER_KIND_DRAFT,
                &ctx.draft_id.to_string(),
            )
            .map_err(|e| ApiError::internal(format!("decrypt draft egress secrets: {e}")))?
            .encrypt_secrets_for_storage(
                ctx.keyring,
                SECRET_OWNER_KIND_CHANNEL,
                &target_channel_id.to_string(),
            )
            .map_err(|e| ApiError::internal(format!("encrypt channel egress secrets: {e}")))?;
    }
    Ok(egress)
}

/// `full_onboarding` 模式：创建或原地更新路由规则、渠道绑定与租户授权。
async fn publish_route(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    draft_id: Uuid,
    supplier_id: Uuid,
    req: &PublishRequest,
    channel_ids: &[Uuid],
) -> Result<(Uuid, Vec<Uuid>), ApiError> {
    let route = req
        .route
        .as_ref()
        .ok_or_else(|| ApiError::validation("full_onboarding 需要 route 字段"))?;
    if channel_ids.is_empty() {
        return Err(ApiError::validation("full_onboarding 需要至少一个 channel"));
    }
    let (product_uuid, product_external_id, existing_own_rule) = resolve_route_product(
        tx,
        route,
        supplier_id,
        draft_id,
        req.options.fail_if_route_exists,
    )
    .await?;

    let metadata = serde_json::json!({
        "source": "upstream_connector",
        "product_external_id": product_external_id,
        "draft_id": draft_id,
    });
    let rid: Uuid = if let Some(existing_rid) = existing_own_rule {
        sqlx::query(
            r"
            UPDATE route_rules
            SET priority = $2, status = 'active', metadata = $3, updated_at = NOW()
            WHERE id = $1
            ",
        )
        .bind(existing_rid)
        .bind(route.priority)
        .bind(&metadata)
        .execute(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("update route_rule: {e}")))?;

        sqlx::query("DELETE FROM route_channel_bindings WHERE route_rule_id = $1")
            .bind(existing_rid)
            .execute(&mut **tx)
            .await
            .map_err(|e| ApiError::internal(format!("clear route bindings: {e}")))?;
        existing_rid
    } else {
        sqlx::query_scalar(
            r"
            INSERT INTO route_rules (tenant_id, product_id, priority, status, metadata)
            VALUES ($1,$2,$3,'active',$4) RETURNING id
            ",
        )
        .bind(route.tenant_id)
        .bind(product_uuid)
        .bind(route.priority)
        .bind(&metadata)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("insert route_rule: {e}")))?
    };

    let binding_ids = insert_route_bindings(tx, rid, channel_ids, route).await?;

    if let Some(ref auth) = req.authorization
        && auth.enabled
    {
        for tid in &auth.tenant_ids {
            sqlx::query(
                r"
                    INSERT INTO tenant_products (tenant_id, product_id, enabled, custom_config)
                    VALUES ($1,$2,true,'{}'::jsonb)
                    ON CONFLICT (tenant_id, product_id)
                    DO UPDATE SET enabled = true, updated_at = NOW()
                    ",
            )
            .bind(tid)
            .bind(product_uuid)
            .execute(&mut **tx)
            .await
            .map_err(|e| ApiError::internal(format!("grant tenant: {e}")))?;
        }
    }
    Ok((rid, binding_ids))
}

async fn insert_route_bindings(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rid: Uuid,
    channel_ids: &[Uuid],
    route: &super::PublishRoute,
) -> Result<Vec<Uuid>, ApiError> {
    let switch_condition = serde_json::json!({
        "max_retries": 1,
        "timeout_ms": 3000,
        "switch_on_timeout": true,
        "switch_on_bad_gateway": true,
        "switch_on_internal_error": false,
        "switch_on_status_codes": []
    });
    let mut binding_ids = Vec::with_capacity(channel_ids.len());
    for (i, cid) in channel_ids.iter().enumerate() {
        let bid: Uuid = sqlx::query_scalar(
            r"
            INSERT INTO route_channel_bindings
                (route_rule_id, channel_id, channel_order, switch_condition, version_tag, weight)
            VALUES ($1,$2,$3,$4,$5,$6) RETURNING id
            ",
        )
        .bind(rid)
        .bind(cid)
        .bind(i32::saturating_from(i + 1))
        .bind(&switch_condition)
        .bind(
            route
                .version_tag
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        )
        .bind(route.weight)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("insert binding: {e}")))?;
        binding_ids.push(bid);
    }
    Ok(binding_ids)
}

async fn record_publish_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    draft: &repo::DraftRow,
    supplier_id: Uuid,
    config_value: &serde_json::Value,
    channels_snap: serde_json::Value,
    req: &PublishRequest,
    actor: &str,
) -> Result<(Uuid, i32), ApiError> {
    let version_no = {
        let n: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(version_no), 0) + 1 FROM upstream_connector_versions WHERE supplier_id = $1",
        )
        .bind(supplier_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("version no: {e}")))?;
        n
    };

    let version_id: Uuid = sqlx::query_scalar(
        r"
        INSERT INTO upstream_connector_versions
            (supplier_id, version_no, config_snapshot, channels_snapshot,
             endpoints_snapshot, comment, published_by)
        VALUES ($1,$2,$3,$4,$5,$6,$7)
        RETURNING id
        ",
    )
    .bind(supplier_id)
    .bind(version_no)
    .bind(config_value)
    .bind(&channels_snap)
    .bind(mask_endpoints_secrets(draft.endpoints.clone()))
    .bind(&req.comment)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("insert version: {e}")))?;

    sqlx::query(
        r"
        UPDATE upstream_connector_drafts
        SET linked_supplier_id = $2, status = 'ready', updated_at = NOW()
        WHERE id = $1
        ",
    )
    .bind(draft.id)
    .bind(supplier_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("link draft: {e}")))?;

    Ok((version_id, version_no))
}

/// 查询并校验路由目标产品，定位当前供应商已绑定的存量规则，并拦截同优先级其他规则冲突。
async fn resolve_route_product(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    route: &super::PublishRoute,
    supplier_id: Uuid,
    draft_id: Uuid,
    fail_if_route_exists: bool,
) -> Result<(Uuid, String, Option<Uuid>), ApiError> {
    let product_external_id = route.product_ref.product_id.trim().to_string();
    let product_row = sqlx::query("SELECT id, enabled FROM products WHERE product_id = $1 LIMIT 1")
        .bind(&product_external_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("query product: {e}")))?
        .ok_or_else(|| ApiError::not_found("product".into(), product_external_id.clone()))?;
    let product_uuid: Uuid = product_row.get("id");
    let enabled: bool = product_row.get("enabled");
    if !enabled {
        return Err(ApiError::validation(format!(
            "产品 {product_external_id} 未启用"
        )));
    }

    let existing_own_rule: Option<Uuid> = sqlx::query_scalar(
        r"
        SELECT rr.id
        FROM route_rules rr
        WHERE rr.product_id = $1
          AND rr.tenant_id IS NOT DISTINCT FROM $2
          AND (
            rr.metadata->>'draft_id' = $3
            OR EXISTS (
              SELECT 1
              FROM route_channel_bindings rcb
              JOIN channels c ON c.id = rcb.channel_id
              WHERE rcb.route_rule_id = rr.id AND c.supplier_id = $4
            )
          )
        ORDER BY rr.updated_at DESC
        LIMIT 1
        ",
    )
    .bind(product_uuid)
    .bind(route.tenant_id)
    .bind(draft_id.to_string())
    .bind(supplier_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("lookup own route_rule: {e}")))?;

    let priority_occupied: bool = sqlx::query_scalar(
        r"
        SELECT EXISTS(
            SELECT 1 FROM route_rules
            WHERE product_id = $1
              AND tenant_id IS NOT DISTINCT FROM $2
              AND priority = $3
              AND ($4::uuid IS NULL OR id <> $4)
        )
        ",
    )
    .bind(product_uuid)
    .bind(route.tenant_id)
    .bind(route.priority)
    .bind(existing_own_rule)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| ApiError::internal(format!("route priority check: {e}")))?;
    let active_other_exists: bool = if existing_own_rule.is_none() && fail_if_route_exists {
        sqlx::query_scalar(
            r"
            SELECT EXISTS(
                SELECT 1 FROM route_rules
                WHERE product_id = $1
                  AND tenant_id IS NOT DISTINCT FROM $2
                  AND status = 'active'
            )
            ",
        )
        .bind(product_uuid)
        .bind(route.tenant_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ApiError::internal(format!("route conflict: {e}")))?
    } else {
        false
    };

    let target_rule = decide_route_upsert_plan(
        &product_external_id,
        route.priority,
        existing_own_rule,
        priority_occupied,
        active_other_exists,
        fail_if_route_exists,
    )?;

    Ok((product_uuid, product_external_id, target_rule))
}

pub(crate) fn prepare_channel_upsert_config(
    supplier_id: Uuid,
    channel_code: &str,
    existing: Option<(Uuid, Uuid, serde_json::Value)>,
    egress: &mazbri_core::ChannelEgressSpec,
) -> Result<(Option<Uuid>, serde_json::Value), ApiError> {
    if let Some((id, existing_supplier_id, existing_config)) = existing {
        if existing_supplier_id != supplier_id {
            return Err(ApiError::ChannelCodeOwnedByOtherSupplier(
                channel_code.to_string(),
            ));
        }
        let merged = channel_config_with_egress(&existing_config, egress)?;
        Ok((Some(id), merged))
    } else {
        let fresh = channel_config_with_egress(&serde_json::json!({}), egress)?;
        Ok((None, fresh))
    }
}

pub(crate) fn decide_route_upsert_plan(
    product_external_id: &str,
    priority: i32,
    existing_own_rule: Option<Uuid>,
    priority_occupied_by_other: bool,
    active_other_exists: bool,
    fail_if_route_exists: bool,
) -> Result<Option<Uuid>, ApiError> {
    if priority_occupied_by_other {
        return Err(ApiError::RouteConflict(format!(
            "产品 {product_external_id} 在优先级 {priority} 下已存在其他路由规则，请调整优先级后重试"
        )));
    }
    if existing_own_rule.is_none() && fail_if_route_exists && active_other_exists {
        return Err(ApiError::RouteConflict(format!(
            "产品 {product_external_id} 已存在其他活跃路由规则，请调整路由策略或关闭冲突拦截"
        )));
    }
    Ok(existing_own_rule)
}

/// 发布前已校验的草稿与展开后的配置。
struct PreparedPublish {
    draft: repo::DraftRow,
    env: std::collections::HashMap<String, String>,
    publish_cfg: SupplierConfig,
    expanded_url: String,
}

/// 读取草稿、展开变量并完成配置 / SSRF / 门禁校验。
async fn prepare_publish(
    pool: &PgPool,
    checker: &SsrfChecker,
    id: Uuid,
    req: &PublishRequest,
    can_force_publish: bool,
    is_super_admin: bool,
) -> Result<PreparedPublish, ApiError> {
    let draft = repo::get_draft(pool, id)
        .await
        .map_err(|e| ApiError::internal(format!("get draft: {e}")))?
        .ok_or_else(|| ApiError::not_found("draft".into(), id.to_string()))?;

    let cfg = SupplierConfig::parse_and_validate(&draft.config)
        .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))?
        .normalize_disabled_sections();
    cfg.validate_upstream_url_for_type(&draft.upstream_url)
        .map_err(|e| ApiError::validation(format!("CONFIG_INVALID: {e}")))?;

    let env = parse_workbench_env(&draft.workbench_env);
    let mut publish_cfg = cfg.clone();
    apply_env_to_supplier_config(&mut publish_cfg, &env);
    let expanded_url = apply_env_str(&draft.upstream_url, &env);

    let recent = repo::list_recent_gate_runs(pool, id, GATE_TTL_HOURS)
        .await
        .map_err(|e| ApiError::internal(format!("gate check: {e}")))?;
    let recent: Vec<RecentGateRun> = recent
        .into_iter()
        .map(|r| RecentGateRun {
            endpoint_key: r.endpoint_key,
            spec_fingerprint: r.spec_fingerprint,
        })
        .collect();
    let eval = evaluate_endpoint_gates(
        &draft.endpoints,
        &env,
        Some(&cfg),
        &draft.upstream_url,
        &recent,
    );
    if !eval.leftover.is_empty() {
        return Err(ApiError::validation(format!(
            "UNRESOLVED_VARS: {}",
            eval.leftover.join(", ")
        )));
    }

    if publish_cfg.is_transparent() {
        ssrf::validate_public_http_url(checker, &expanded_url)
            .await
            .map_err(|e| ApiError::validation(format!("SSRF_BLOCKED: {e}")))?;
        if let Some(ref auth) = publish_cfg.auth_flow
            && auth.enabled
            && !auth.token_url.trim().is_empty()
        {
            ssrf::validate_public_http_url(checker, &auth.token_url)
                .await
                .map_err(|e| ApiError::validation(format!("SSRF_BLOCKED token_url: {e}")))?;
        }
    }

    check_publish_gates(&eval.items, req, can_force_publish)?;

    guard_endpoints_tls_mutation(Some(&draft.endpoints), None, is_super_admin)?;
    if !is_super_admin {
        let preview_cfg_value = publish_cfg
            .to_json_value()
            .map_err(|e| ApiError::validation(e.to_string()))?;
        let existing_sup_cfg: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT config FROM suppliers WHERE supplier_code = $1")
                .bind(req.supplier.supplier_code.trim())
                .fetch_optional(pool)
                .await
                .map_err(|e| ApiError::internal(format!("lookup supplier config: {e}")))?;
        guard_privileged_tls_mutation(Some(&preview_cfg_value), existing_sup_cfg.as_ref(), false)?;
    }

    Ok(PreparedPublish {
        draft,
        env,
        publish_cfg,
        expanded_url,
    })
}

/// 发布审计所需字段。
struct PublishAuditInfo<'a> {
    user_id: Uuid,
    draft_id: Uuid,
    req: &'a PublishRequest,
    supplier_id: Uuid,
    supplier_code: &'a str,
    channel_ids: &'a [Uuid],
    version_id: Uuid,
    version_no: i32,
    route_version: i64,
    client_ip: Option<String>,
    config_value: serde_json::Value,
}

fn publish_audit_request(info: &PublishAuditInfo<'_>) -> AuditLogRequest {
    AuditLogRequest {
        user_id: Some(info.user_id),
        action: if info.req.options.force.force_publish {
            AuditAction::ConnectorForcePublish
        } else {
            AuditAction::ConnectorPublish
        },
        resource_type: AuditResourceType::Supplier,
        resource_id: Some(info.supplier_id.to_string()),
        details: Some(serde_json::json!({
            "draft_id": info.draft_id,
            "supplier_id": info.supplier_id,
            "channel_ids": info.channel_ids,
            "version_id": info.version_id,
            "version_no": info.version_no,
            "mode": info.req.mode,
            "route_version": info.route_version,
            "force": info.req.options.force.force_publish,
            "force_reason": info.req.options.force.force_reason,
        })),
        ip_address: info.client_ip.clone(),
        new_value: Some(serde_json::json!({
            "supplier_code": info.supplier_code,
            "config": mask_config_credentials(info.config_value.clone()),
        })),
        ..Default::default()
    }
}

/// 校验并返回 `(supplier_code, name)`（均已 trim）。
fn supplier_identity(req: &PublishRequest) -> Result<(&str, &str), ApiError> {
    let supplier_code = req.supplier.supplier_code.trim();
    let name = req.supplier.name.trim();
    if supplier_code.is_empty() || name.is_empty() {
        return Err(ApiError::validation(
            "supplier.supplier_code / name 不能为空",
        ));
    }
    Ok((supplier_code, name))
}

fn force_publish_warnings(req: &PublishRequest) -> Vec<String> {
    if req.options.force.force_publish {
        vec![format!(
            "force_publish: {}",
            req.options.force.force_reason.clone().unwrap_or_default()
        )]
    } else {
        Vec::new()
    }
}

/// 读取全局路由版本号（失败时为 0，仅用于展示）。
async fn current_route_version(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT version FROM route_sync_metadata WHERE key = 'global_route_version'")
        .fetch_one(pool)
        .await
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use mazbri_core::{ADAPTER_HTTP_JSON, ChannelEgressSpec, EgressRequestSpec, ErrorResponse};

    fn sample_egress() -> ChannelEgressSpec {
        ChannelEgressSpec {
            adapter: ADAPTER_HTTP_JSON.into(),
            base_url: "https://partner.example.com".into(),
            request: EgressRequestSpec {
                method: "POST".into(),
                path: "/sm4".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn cross_supplier_channel_code_conflict_returns_409() {
        let supplier_a = Uuid::new_v4();
        let supplier_b = Uuid::new_v4();
        let ch_id = Uuid::new_v4();
        let err = prepare_channel_upsert_config(
            supplier_a,
            "CH-SHARED",
            Some((ch_id, supplier_b, serde_json::json!({}))),
            &sample_egress(),
        )
        .expect_err("must reject cross-supplier channel takeover");
        assert_eq!(err.status_code(), StatusCode::CONFLICT);
        assert_eq!(err.error_code(), "CHANNEL_CODE_OWNED_BY_OTHER_SUPPLIER");
    }

    #[test]
    fn same_supplier_republish_preserves_channel_extension_keys_and_updates_own_route() {
        let supplier_a = Uuid::new_v4();
        let ch_id = Uuid::new_v4();
        let existing_cfg = serde_json::json!({
            "sla_tier": "platinum",
            "egress": {
                "adapter": "http_json",
                "base_url": "https://old.example.com",
                "request": { "method": "GET", "path": "/old", "body_encoding": "json" }
            }
        });
        let (target_ch, merged_cfg) = prepare_channel_upsert_config(
            supplier_a,
            "CH-OWN",
            Some((ch_id, supplier_a, existing_cfg)),
            &sample_egress(),
        )
        .expect("same supplier must update in-place");
        assert_eq!(target_ch, Some(ch_id));
        assert_eq!(merged_cfg["sla_tier"], "platinum");
        assert_eq!(merged_cfg["egress"]["request"]["path"], "/sm4");

        let own_rule_id = Uuid::new_v4();
        let chosen =
            decide_route_upsert_plan("PROD-001", 100, Some(own_rule_id), false, true, true)
                .expect("own route must update in-place without conflict");
        assert_eq!(chosen, Some(own_rule_id));

        let prio_err =
            decide_route_upsert_plan("PROD-001", 100, Some(own_rule_id), true, true, true)
                .expect_err("priority occupied by another rule must return 409");
        assert_eq!(prio_err.status_code(), StatusCode::CONFLICT);
        assert_eq!(prio_err.error_code(), "ROUTE_CONFLICT");
    }
}
