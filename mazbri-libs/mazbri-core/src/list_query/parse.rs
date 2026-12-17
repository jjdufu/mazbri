use super::error::ListQueryError;
use super::types::ListFilter;

/// Parse JSON filters array parameter.
///
/// # Errors
///
/// 底层依赖（数据库、网络、序列化或参数校验）失败时返回错误。
pub fn parse_filters_json(raw: Option<&str>) -> Result<Vec<ListFilter>, ListQueryError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<ListFilter>>(raw)
        .map_err(|e| ListQueryError::parse(format!("Invalid filters JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use super::super::types::FilterOp;
    use super::*;

    #[test]
    fn parse_json_filters() {
        let raw = r#"[{"field":"duration_ms","op":"gt","value":100}]"#;
        let filters = parse_filters_json(Some(raw)).expect("parse");
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].field, "duration_ms");
        assert_eq!(filters[0].op, FilterOp::Gt);
    }
}
