//! 平台通用的 `JSONPath` 子集：`$`、`$.a.b`、`$.a[0].b`、`$.items[2]`。
//!
//! 运行时取值（`mazbri-upstream-runtime`）与配置校验（如认证失效规则的 `body_match.path`）
//! 共用同一个解析器，保证「能保存的路径一定能取值」。

/// 严格对象字段路径允许的最大数组下标（防骨架生成时内存膨胀）。
pub const MAX_OBJECT_FIELD_INDEX: usize = 256;

/// 面向租户 L1 JSON 对象字段提取的公开路径段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSegment<'a> {
    Key(&'a str),
    Index(usize),
}

/// 解析后的一段路径。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment<'a> {
    Key(&'a str),
    Index(usize),
}

/// 把路径解析为段序列；`$` 或空串表示根。
fn parse(path: &str) -> Result<Vec<Segment<'_>>, String> {
    let path = path.trim();
    if path == "$" || path.is_empty() {
        return Ok(Vec::new());
    }
    let Some(rest) = path.strip_prefix("$.") else {
        return Err(format!("JSONPath 必须以 `$.` 开头：{path}"));
    };
    let mut segments = Vec::new();
    for part in rest.split('.') {
        if part.is_empty() {
            continue;
        }
        if let Some((name, tail)) = part.split_once('[') {
            if !name.is_empty() {
                segments.push(Segment::Key(name));
            }
            let idx = tail
                .strip_suffix(']')
                .ok_or_else(|| format!("JSONPath 下标缺少 `]`：{part}"))?;
            let idx: usize = idx
                .parse()
                .map_err(|_| format!("JSONPath 下标必须是非负整数：{part}"))?;
            segments.push(Segment::Index(idx));
        } else {
            segments.push(Segment::Key(part));
        }
    }
    Ok(segments)
}

/// 校验路径语法。
///
/// # Errors
///
/// 路径不以 `$.` 开头（且不是 `$`）、下标缺少 `]` 或下标不是非负整数时返回错误说明。
pub fn validate_json_path(path: &str) -> Result<(), String> {
    parse(path).map(|_| ())
}

fn parse_non_root_segments(path: &str) -> Result<Vec<Segment<'_>>, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "$" || trimmed == "$." {
        return Err("JSONPath 不能为空或指向根节点".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("JSONPath 不能包含控制字符".to_string());
    }
    let Some(rest) = trimmed.strip_prefix("$.") else {
        return Err(format!("JSONPath 必须以 `$.` 开头：{trimmed}"));
    };
    if rest.is_empty() || rest.starts_with('.') || rest.ends_with('.') || rest.contains("..") {
        return Err(format!("JSONPath 包含空段：{trimmed}"));
    }

    let mut segments = Vec::new();
    for (seg_idx, part) in rest.split('.').enumerate() {
        if part.is_empty() {
            return Err(format!("JSONPath 包含空段：{trimmed}"));
        }
        if let Some((name, tail)) = part.split_once('[') {
            if seg_idx == 0 && name.is_empty() {
                return Err(format!("JSONPath 顶层必须为对象键名：{trimmed}"));
            }
            if name.contains(']') {
                return Err(format!("JSONPath 括号语法非法：{part}"));
            }
            let Some(idx_str) = tail.strip_suffix(']') else {
                return Err(format!("JSONPath 下标缺少 `]`：{part}"));
            };
            if idx_str.is_empty()
                || idx_str.contains('[')
                || idx_str.contains(']')
                || !idx_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(format!("JSONPath 下标必须为单层非负整数：{part}"));
            }
            let idx: usize = idx_str
                .parse()
                .map_err(|_| format!("JSONPath 下标超出范围：{part}"))?;
            if !name.is_empty() {
                segments.push(Segment::Key(name));
            }
            segments.push(Segment::Index(idx));
        } else {
            if part.contains(']') {
                return Err(format!("JSONPath 包含孤立 `]`：{part}"));
            }
            segments.push(Segment::Key(part));
        }
    }

    if segments.is_empty() {
        return Err(format!("JSONPath 解析结果为空：{trimmed}"));
    }
    Ok(segments)
}

/// 严格校验非根 `JSONPath`（必须以 `$.` 开头，拒绝 `""`、`"$"`、`"$."`、连续点号及非法数组下标）。
///
/// # Errors
///
/// 路径不是合法的非根 `JSONPath` 时返回错误说明。
pub fn validate_non_root_json_path(path: &str) -> Result<(), String> {
    parse_non_root_segments(path).map(|_| ())
}

/// 按严格非根路径原地替换已存在的节点值；路径非法、缺失或容器类型不匹配时返回 `false`（不静默造字段）。
pub fn set_by_path(
    root: &mut serde_json::Value,
    path: &str,
    replacement: serde_json::Value,
) -> bool {
    let Ok(segments) = parse_non_root_segments(path) else {
        return false;
    };
    let mut current = root;
    for seg in segments {
        current = match seg {
            Segment::Key(key) => {
                let Some(obj) = current.as_object_mut() else {
                    return false;
                };
                let Some(next) = obj.get_mut(key) else {
                    return false;
                };
                next
            }
            Segment::Index(idx) => {
                let Some(arr) = current.as_array_mut() else {
                    return false;
                };
                let Some(next) = arr.get_mut(idx) else {
                    return false;
                };
                next
            }
        };
    }
    *current = replacement;
    true
}

/// 按路径取值；路径非法或节点不存在时返回 `None`。
#[must_use]
pub fn extract_by_path(value: &serde_json::Value, path: &str) -> Option<serde_json::Value> {
    let segments = parse(path).ok()?;
    let mut current = value;
    for seg in segments {
        current = match seg {
            Segment::Key(k) => current.get(k)?,
            Segment::Index(i) => current.get(i)?,
        };
    }
    Some(current.clone())
}

/// 严格解析租户 L1 JSON 对象字段路径（允许裸路径 `a.b` 或 `$.a.b`，支持单层数组下标 `files[0].b64`）。
///
/// # Errors
///
/// 路径为空、为根 `$`/`$.`、含控制字符、空段、非法下标或顶层非对象键时返回错误说明。
pub fn parse_object_field_path(raw: &str) -> Result<Vec<PathSegment<'_>>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "$" || trimmed == "$." {
        return Err("字段路径不能为空或指向根节点".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("字段路径不能包含控制字符".to_string());
    }
    let rest = if let Some(after) = trimmed.strip_prefix("$.") {
        after
    } else if trimmed.starts_with('[') || trimmed.starts_with('$') {
        return Err(format!("字段路径格式非法：{trimmed}"));
    } else {
        trimmed
    };
    if rest.is_empty() || rest.starts_with('.') || rest.ends_with('.') || rest.contains("..") {
        return Err(format!("字段路径包含空段：{trimmed}"));
    }

    let mut segments = Vec::new();
    for (seg_idx, part) in rest.split('.').enumerate() {
        if part.is_empty() {
            return Err(format!("字段路径包含空段：{trimmed}"));
        }
        if let Some((name, tail)) = part.split_once('[') {
            if seg_idx == 0 && name.is_empty() {
                return Err(format!("字段路径顶层必须为对象键名：{trimmed}"));
            }
            if name.contains(']') {
                return Err(format!("字段路径括号语法非法：{part}"));
            }
            let Some(idx_str) = tail.strip_suffix(']') else {
                return Err(format!("字段路径下标缺少 `]`：{part}"));
            };
            if idx_str.is_empty()
                || idx_str.contains('[')
                || idx_str.contains(']')
                || !idx_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(format!("字段路径下标必须为单层非负整数：{part}"));
            }
            let idx: usize = idx_str
                .parse()
                .map_err(|_| format!("字段路径下标超出范围：{part}"))?;
            if idx > MAX_OBJECT_FIELD_INDEX {
                return Err(format!(
                    "字段路径下标 {idx} 超出上限 {MAX_OBJECT_FIELD_INDEX}：{part}"
                ));
            }
            if !name.is_empty() {
                segments.push(PathSegment::Key(name));
            }
            segments.push(PathSegment::Index(idx));
        } else {
            if part.contains(']') {
                return Err(format!("字段路径包含孤立 `]`：{part}"));
            }
            segments.push(PathSegment::Key(part));
        }
    }

    if segments.is_empty() {
        return Err(format!("字段路径解析结果为空：{trimmed}"));
    }
    Ok(segments)
}

/// 校验并归一化对象字段路径为标准 `$.xxx` 形态，可直接传入 [`extract_by_path`]。
///
/// # Errors
///
/// 路径不符合对象字段路径语法时返回错误说明。
pub fn normalize_object_field_path(raw: &str) -> Result<String, String> {
    parse_object_field_path(raw)?;
    let trimmed = raw.trim();
    if trimmed.starts_with("$.") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("$.{trimmed}"))
    }
}

/// 校验租户 L1 JSON 对象字段路径语法。
///
/// # Errors
///
/// 路径不符合对象字段路径语法时返回错误说明。
pub fn validate_object_field_path(raw: &str) -> Result<(), String> {
    parse_object_field_path(raw).map(|_| ())
}

fn insert_skeleton_path(
    slot: &mut serde_json::Value,
    segments: &[PathSegment<'_>],
    default_leaf_value: serde_json::Value,
) {
    let Some((&first, rest)) = segments.split_first() else {
        if slot.is_null() {
            *slot = default_leaf_value;
        }
        return;
    };
    match first {
        PathSegment::Key(key) => {
            if !slot.is_object() {
                *slot = serde_json::Value::Object(serde_json::Map::new());
            }
            if let serde_json::Value::Object(map) = slot {
                let child = map
                    .entry(key.to_string())
                    .or_insert(serde_json::Value::Null);
                insert_skeleton_path(child, rest, default_leaf_value);
            }
        }
        PathSegment::Index(idx) => {
            if !slot.is_array() {
                *slot = serde_json::Value::Array(Vec::new());
            }
            if let serde_json::Value::Array(arr) = slot {
                if arr.len() <= idx {
                    arr.resize(idx + 1, serde_json::Value::Null);
                }
                insert_skeleton_path(&mut arr[idx], rest, default_leaf_value);
            }
        }
    }
}

/// 按一组 `(source_field, default_leaf_value)` 构建嵌套 JSON 对象/数组默认骨架。
#[must_use]
pub fn build_object_skeleton<'a, I>(fields: I) -> serde_json::Value
where
    I: IntoIterator<Item = (&'a str, serde_json::Value)>,
{
    let mut root = serde_json::Value::Object(serde_json::Map::new());
    for (raw_path, default_leaf_value) in fields {
        let Ok(segments) = parse_object_field_path(raw_path) else {
            continue;
        };
        insert_skeleton_path(&mut root, &segments, default_leaf_value);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_simple_path() {
        let v = serde_json::json!({"data": {"token": "abc"}});
        let t = extract_by_path(&v, "$.data.token").unwrap();
        assert_eq!(t.as_str(), Some("abc"));
    }

    #[test]
    fn extract_array_index_and_root() {
        let v = serde_json::json!({"errors": [{"extensions": {"code": "UNAUTH"}}]});
        let t = extract_by_path(&v, "$.errors[0].extensions.code").unwrap();
        assert_eq!(t.as_str(), Some("UNAUTH"));
        assert_eq!(extract_by_path(&v, "$").unwrap(), v);
    }

    #[test]
    fn validate_accepts_supported_subset() {
        for p in ["$", "$.code", "$.error.status", "$.items[0].id", "$.a[3]"] {
            assert!(validate_json_path(p).is_ok(), "{p}");
        }
    }

    #[test]
    fn validate_rejects_bad_paths() {
        for p in ["code", "$code", "$.a[x]", "$.a[1", "$.a[-1]"] {
            assert!(validate_json_path(p).is_err(), "{p}");
        }
    }

    #[test]
    fn object_field_path_accepts_valid_forms() {
        assert_eq!(normalize_object_field_path("photo").unwrap(), "$.photo");
        assert_eq!(
            normalize_object_field_path("customBody.photo").unwrap(),
            "$.customBody.photo"
        );
        assert_eq!(
            normalize_object_field_path("$.files[0].b64").unwrap(),
            "$.files[0].b64"
        );
        assert_eq!(
            normalize_object_field_path("items[2]").unwrap(),
            "$.items[2]"
        );
        assert_eq!(
            parse_object_field_path("$.files[0].b64").unwrap(),
            vec![
                PathSegment::Key("files"),
                PathSegment::Index(0),
                PathSegment::Key("b64"),
            ]
        );
        assert!(validate_object_field_path("items[256]").is_ok());
    }

    #[test]
    fn object_field_path_rejects_invalid_forms() {
        for bad in [
            "",
            "   ",
            "$",
            "$.",
            "a..b",
            "$.a..b",
            "a.",
            ".a",
            "[0]",
            "$.[0]",
            "$foo",
            "files[0][1]",
            "files[999]",
            "files[257]",
            "files[-1]",
            "files[+1]",
            "a]b",
            "a\nb",
        ] {
            assert!(
                validate_object_field_path(bad).is_err(),
                "expected invalid object field path: {bad:?}"
            );
        }
    }

    #[test]
    fn build_object_skeleton_builds_nested_and_preserves_existing() {
        let skel = build_object_skeleton([
            ("filename", serde_json::json!("a.jpg")),
            ("files[0].b64", serde_json::json!("")),
            ("files[1].b64", serde_json::json!("")),
            ("filename", serde_json::json!("ignored.jpg")),
        ]);
        assert_eq!(
            skel,
            serde_json::json!({
                "filename": "a.jpg",
                "files": [
                    { "b64": "" },
                    { "b64": "" }
                ]
            })
        );
    }

    #[test]
    fn validate_non_root_json_path_accepts_and_rejects_strictly() {
        for good in [
            "$.code",
            "$.data.report_url",
            "$.items[0].url",
            "$.a[12].b[0]",
        ] {
            assert!(validate_non_root_json_path(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "   ",
            "$",
            "$.",
            "code",
            "a.b",
            "$.a..b",
            "$.a.",
            "$.[0]",
            "$.a[x]",
            "$.a[-1]",
            "$.a[+1]",
            "$.a[0][1]",
            "$.a[1",
            "$.a]b",
            "$.a\nb",
        ] {
            assert!(validate_non_root_json_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn set_by_path_updates_existing_only_and_never_creates_missing_fields() {
        let mut v = serde_json::json!({
            "data": {
                "report_url": "https://old.example.com/a.pdf",
                "items": [
                    { "url": "https://old.example.com/0.pdf" }
                ]
            }
        });
        assert!(set_by_path(
            &mut v,
            "$.data.report_url",
            serde_json::json!("https://gw.example.com/v1/files/tok.pdf")
        ));
        assert_eq!(
            v["data"]["report_url"],
            "https://gw.example.com/v1/files/tok.pdf"
        );
        assert!(set_by_path(
            &mut v,
            "$.data.items[0].url",
            serde_json::json!("https://gw.example.com/v1/files/tok0.pdf")
        ));
        assert_eq!(
            v["data"]["items"][0]["url"],
            "https://gw.example.com/v1/files/tok0.pdf"
        );

        let before = v.clone();
        assert!(!set_by_path(
            &mut v,
            "$.data.missing",
            serde_json::json!("x")
        ));
        assert!(!set_by_path(
            &mut v,
            "$.data.items[1].url",
            serde_json::json!("x")
        ));
        assert!(!set_by_path(
            &mut v,
            "$.data.report_url.nested",
            serde_json::json!("x")
        ));
        assert!(!set_by_path(&mut v, "$", serde_json::json!({})));
        assert!(!set_by_path(
            &mut v,
            "$.data..report_url",
            serde_json::json!("x")
        ));
        assert_eq!(v, before);
    }
}
