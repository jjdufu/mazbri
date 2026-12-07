#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizationError(pub String);

impl std::fmt::Display for SanitizationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Sanitization error: {}", self.0)
    }
}

impl std::error::Error for SanitizationError {}

/// # Errors
///
/// 当 LIKE 参数为空或包含白名单之外的字符时返回错误。
pub fn validate_like_param(value: &str) -> std::result::Result<String, SanitizationError> {
    if value.is_empty() {
        return Err(SanitizationError(
            "LIKE parameter cannot be empty".to_string(),
        ));
    }
    for (i, ch) in value.chars().enumerate() {
        match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | ':' | '/' | '.' | '%' | '_' => {}
            _ => {
                return Err(SanitizationError(format!(
                    "invalid character '{ch}' at position {i} in LIKE parameter"
                )));
            }
        }
    }
    let escaped = value.replace('_', "\\_");
    Ok(escaped)
}

/// # Errors
///
/// 当输入不是合法的 36 位标准连字符 UUID 时返回错误。
pub fn validate_uuid_param(value: &str) -> std::result::Result<&str, SanitizationError> {
    if value.len() != 36 || uuid::Uuid::parse_str(value).is_err() {
        return Err(SanitizationError(format!(
            "invalid UUID parameter: expected 36-character hyphenated UUID, got length {}",
            value.len()
        )));
    }
    Ok(value)
}

/// # Errors
///
/// 当数值为负或超过上限 `max` 时返回错误。
pub fn validate_numeric_param(value: i64, max: i64) -> std::result::Result<i64, SanitizationError> {
    if value < 0 {
        return Err(SanitizationError(format!(
            "numeric value must be non-negative, got {value}"
        )));
    }
    if value > max {
        return Err(SanitizationError(format!(
            "numeric value {value} exceeds maximum {max}"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_param_uses_uuid_parse_and_rejects_malformed() {
        let valid = "23222057-38d7-48ed-be6c-22e7eefa9add";
        assert_eq!(validate_uuid_param(valid).expect("valid"), valid);
        assert!(validate_uuid_param("").is_err());
        assert!(validate_uuid_param("2322205738d748edbe6c22e7eefa9add").is_err());
        assert!(validate_uuid_param("23222057-38d7-48ed-be6c-22e7eefa9ad'").is_err());
    }
}
